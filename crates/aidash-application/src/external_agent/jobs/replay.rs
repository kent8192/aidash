//! Recover transcript evidence without repeating an ACP prompt.
use super::{State, acknowledge, verify_observation};
use crate::{Result, ports::capabilities::reconciliation::OperationReconciliationScope};
use aidash_domain::{
	capabilities::operations::reconciliation::Snapshot, external_agent::JOBS_PATH,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub(super) const CHECKPOINT: &str = "_history_recovery";

#[derive(Deserialize, Serialize)]
pub(super) struct Replay {
	job_id: Uuid,
	session: String,
	submitted: bool,
	received: bool,
}

pub fn job(result: &Value) -> Option<Uuid> {
	serde_json::from_value(result[CHECKPOINT]["job_id"].clone()).ok()
}

pub(super) fn load(result: &Value) -> Result<Option<Replay>> {
	Ok(serde_json::from_value(result[CHECKPOINT].clone())?)
}

pub(super) fn start(result: &mut Value, session: Option<&str>) -> Result<bool> {
	let Some(session) = session.filter(|id| !id.is_empty() && id.len() <= 1024) else {
		result["history_recovery"] = json!("unavailable");
		return Ok(false);
	};
	result[CHECKPOINT] = serde_json::to_value(Replay {
		job_id: Uuid::new_v4(),
		session: session.into(),
		submitted: false,
		received: false,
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
	operation.state = "uncertain".into();
	operation.result["runner_acknowledged"] = json!(true);
	operation
		.result
		.as_object_mut()
		.expect("operation result")
		.remove(CHECKPOINT);
}

impl Replay {
	pub(super) async fn drive(
		mut self,
		scope: &mut dyn OperationReconciliationScope,
		run: Uuid,
		operation: &mut Snapshot,
		cancelling: bool,
	) -> Result<()> {
		if self.received {
			acknowledge(scope, self.job_id).await?;
			finish(operation);
			return Ok(());
		}
		let path = format!("{JOBS_PATH}/{}", self.job_id);
		let observed = if cancelling {
			if !self.submitted {
				acknowledge(scope, operation.id).await?;
			}
			scope
				.request("POST", &format!("{path}/cancel"), None)
				.await?
		} else if self.submitted {
			scope.request("GET", &path, None).await?
		} else {
			// The original exchange was committed before retiring its receipt.
			acknowledge(scope, operation.id).await?;
			let mut body = json!({"operation_id":self.job_id,"profile_id":operation.input["profile_id"],
				"job":{"harness":operation.input["job"]["harness"],"timeout_seconds":45,
					"request":{"operation":"recover_history","session": self.session}}});
			if super::api_key_gateway_active(scope, operation) {
				match scope.external_agent_claude_gateway(operation.id).await {
					Ok(Some(gateway)) => {
						body["job"]["gateway"] = serde_json::to_value(gateway)?;
					}
					Ok(None) => {}
					Err(ref error) if super::is_secret_unavailable(error) => {}
					Err(error) => return Err(error),
				}
			}
			scope.request("POST", JOBS_PATH, Some(body)).await?
		};
		let observed = verify_observation(self.job_id, observed)?;
		self.submitted = true;
		if matches!(observed.state, State::Absent) {
			operation.result["history_recovery"] = json!("unavailable");
			finish(operation);
			return Ok(());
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
						.record_external_agent_history(run, self.job_id, records)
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
		operation.result[CHECKPOINT] = serde_json::to_value(self)?;
		Ok(())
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
