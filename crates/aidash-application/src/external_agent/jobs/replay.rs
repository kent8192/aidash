//! Recover transcript evidence without repeating an ACP prompt.
use super::{
	ExternalAgentGateway, RunnerCapabilities, State, acknowledge, authorize_scope,
	find_or_withdraw, merge_direct_control_completion, persist, reattach_control_if_awaiting,
	state_matches, verify_observation,
};
use crate::{
	Result,
	ports::capabilities::{
		reconciliation::{OperationReconciliationRepository, in_scope},
		runner::RunnerTransport,
	},
};
use aidash_domain::capabilities::operations::OperationState;
use aidash_domain::{
	capabilities::operations::reconciliation::Snapshot,
	external_agent::{AcpProfileMode, JOBS_PATH},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub(super) const CHECKPOINT: &str = "_history_recovery";

#[derive(Deserialize, Serialize)]
pub(super) struct Replay {
	pub(super) job_id: Uuid,
	pub(super) session: String,
	pub(super) submitted: bool,
	pub(super) received: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(super) runner_capabilities: Option<RunnerCapabilities>,
}

pub fn job(result: &Value) -> Option<Uuid> {
	serde_json::from_value(result[CHECKPOINT]["job_id"].clone()).ok()
}

pub(super) fn load(result: &Value) -> Result<Option<Replay>> {
	Ok(serde_json::from_value(result[CHECKPOINT].clone())?)
}

pub(super) fn start(
	result: &mut Value,
	session: Option<&str>,
	runner_capabilities: Option<RunnerCapabilities>,
) -> Result<bool> {
	let Some(session) = session.filter(|id| !id.is_empty() && id.len() <= 1024) else {
		result["history_recovery"] = json!("unavailable");
		return Ok(false);
	};
	result[CHECKPOINT] = serde_json::to_value(Replay {
		job_id: Uuid::new_v4(),
		session: session.into(),
		submitted: false,
		received: false,
		runner_capabilities,
	})?;
	result["history_recovery"] = json!("pending");
	Ok(true)
}

pub(super) fn abandoned(operation: &mut Snapshot) -> bool {
	if operation.result[CHECKPOINT].is_null() {
		return false;
	}
	if operation.result["history_recovery"] == "pending" {
		operation.result["history_recovery"] = json!("unavailable");
	}
	finish(operation);
	true
}

fn finish(operation: &mut Snapshot) {
	operation.state = OperationState::Uncertain;
	operation.result["runner_acknowledged"] = json!(true);
	operation
		.result
		.as_object_mut()
		.expect("operation result")
		.remove(CHECKPOINT);
}

impl Replay {
	#[allow(clippy::too_many_arguments)] // The gateway and its absence are separate facts.
	pub(super) async fn drive(
		mut self,
		outside: &mut crate::OutsideTx,
		repository: &dyn OperationReconciliationRepository,
		runner: &dyn RunnerTransport,
		snapshot: &Snapshot,
		expected: &Snapshot,
		cancelling: bool,
		gateway: Option<ExternalAgentGateway>,
		sent_without_key: bool,
	) -> Result<()> {
		if self.received {
			acknowledge(outside, runner, self.job_id).await?;
			let _ = repository
				.direct_control_finish(outside, snapshot, self.job_id)
				.await;
			return in_scope(repository, outside, snapshot, move |scope, _| {
				Box::pin(async move {
					let Some((loaded, current_cancelling)) =
						authorize_scope(scope, expected.id, snapshot.run_id).await?
					else {
						return Ok(());
					};
					let mut operation = loaded.operation;
					if !state_matches(&operation, expected, current_cancelling, cancelling) {
						return Ok(());
					}
					let before = operation.state;
					finish(&mut operation);
					persist(scope, &mut operation, before).await
				})
			})
			.await;
		}
		let path = format!("{JOBS_PATH}/{}", self.job_id);
		let observed = if cancelling {
			if !self.submitted {
				acknowledge(outside, runner, expected.id).await?;
			}
			runner
				.request(outside, "POST", &format!("{path}/cancel"), None)
				.await?
		} else if self.submitted {
			let observed = runner.request(outside, "GET", &path, None).await?;
			reattach_control_if_awaiting(
				outside,
				repository,
				runner,
				snapshot,
				&path,
				self.job_id,
				observed,
			)
			.await?
		} else {
			// The original exchange was committed before retiring its receipt.
			acknowledge(outside, runner, expected.id).await?;
			if sent_without_key {
				// Without its key the replay must not start. A copy that an earlier
				// pass sent may still have the history.
				find_or_withdraw(outside, runner, &path).await?
			} else {
				let mut body = json!({"operation_id":self.job_id,"profile_id":expected.input["profile_id"],
				"tenant":snapshot.tenant,
				"job":{"harness":expected.input["job"]["harness"],"timeout_seconds":45,
					"request":{"operation":"recover_history","session": self.session}}});
				if let Some(gateway) = gateway {
					body["job"]["gateway"] = serde_json::to_value(gateway)?;
				}
				if let Some(capabilities) = &self.runner_capabilities {
					let mode = if capabilities.direct_control {
						capabilities.effective_profile_mode(
							&body["job"]["request"],
							!body["job"]["gateway"].is_null(),
							body["job"]["harness"].as_str().unwrap_or(""),
						)
					} else {
						// Legacy Runner mode stores sessions only on the master profile.
						AcpProfileMode::MasterSerialized
					};
					body["profile_mode"] = json!(mode);
					if capabilities.credential_generation
						&& let Some(generation) = expected.input["credential_generation"].as_u64()
					{
						body["credential_generation"] = json!(generation);
					}
					if capabilities.direct_control
						&& let Some(control) = repository
							.prepare_external_agent_direct_control(
								outside,
								snapshot,
								self.job_id,
								mode,
								&body["job"],
								&[],
								Some(expected.id),
							)
							.await?
					{
						body["control"] = serde_json::to_value(control)?;
					}
				}
				runner
					.request(outside, "POST", JOBS_PATH, Some(&body))
					.await?
			}
		};
		let mut observed = verify_observation(self.job_id, observed)?;
		if matches!(observed.state, State::Completed | State::Uncertain)
			&& observed.reply.is_none()
			&& let Some(payload) = repository
				.direct_control_completion(outside, snapshot, self.job_id)
				.await?
		{
			merge_direct_control_completion(&mut observed, payload)?;
		}
		self.submitted = true;

		in_scope(repository, outside, snapshot, move |scope, _| {
			Box::pin(async move {
				let Some((loaded, current_cancelling)) =
					authorize_scope(scope, expected.id, snapshot.run_id).await?
				else {
					return Ok(());
				};
				let mut operation = loaded.operation;
				if !state_matches(&operation, expected, current_cancelling, cancelling) {
					return Ok(());
				}
				let before = operation.state;
				if matches!(observed.state, State::Absent) {
					operation.result["history_recovery"] = json!("unavailable");
					finish(&mut operation);
					return persist(scope, &mut operation, before).await;
				}
				if observed.state.settled() {
					let mut status = "unavailable";
					if let Some(reply) = observed.reply
						&& matches!(observed.state, State::Completed | State::Uncertain)
						&& reply.session.as_deref() == Some(self.session.as_str())
						&& !reply.prompt_queued
					{
						let records = replayed_records(reply.records);
						if !records.is_empty() {
							scope
								.record_external_agent_history(
									expected.run_id,
									self.job_id,
									records,
								)
								.await?;
							operation.result["recovered_exchange_id"] = json!(self.job_id);
							status = if matches!(observed.state, State::Completed)
								&& reply.status == "history_replayed"
								&& !reply.history_truncated
							{
								"replayed"
							} else {
								"partial"
							};
						}
					}
					operation.result["history_recovery"] = json!(status);
					self.received = true;
				}
				operation.result[CHECKPOINT] = serde_json::to_value(&self)?;
				persist(scope, &mut operation, before).await
			})
		})
		.await
	}
}

/// Keep only replay evidence and give it consecutive citations in its own exchange.
pub fn replayed_records(mut records: Vec<Value>) -> Vec<Value> {
	records.retain(|record| record["source"] == "replayed");
	for (index, record) in records.iter_mut().enumerate() {
		record["sequence"] = json!(index + 1);
	}
	records
}
