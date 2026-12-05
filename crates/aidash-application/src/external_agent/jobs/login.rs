//! Sign-in uses a second job with the same account profile and no Task prompt.
use super::{State, acknowledge, verify_observation};
use crate::{Error, Result, ports::capabilities::reconciliation::OperationReconciliationScope};
use aidash_domain::{
	browser::HANDOVER_SECONDS, capabilities::operations::reconciliation::Snapshot,
	external_agent::JOBS_PATH,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
pub(super) struct Login {
	job_id: Uuid,
	submitted: bool,
	request: Option<Uuid>,
	completed: Option<bool>,
}

impl Login {
	pub(super) fn new() -> Self {
		Self {
			job_id: Uuid::new_v4(),
			submitted: false,
			request: None,
			completed: None,
		}
	}

	pub(super) async fn drive(
		mut self,
		scope: &mut dyn OperationReconciliationScope,
		operation: &mut Snapshot,
		cancelling: bool,
	) -> Result<()> {
		if let Some(signed_in) = self.completed {
			acknowledge(scope, self.job_id).await?;
			if !cancelling && let Some(request) = self.request {
				scope
					.close_external_agent_handover(request, signed_in)
					.await?;
			}
			finish(operation, signed_in, cancelling, true);
			return Ok(());
		}
		let path = format!("{JOBS_PATH}/{}", self.job_id);
		let observed = if cancelling {
			scope
				.request("POST", &format!("{path}/cancel"), None)
				.await?
		} else if self.submitted {
			scope.request("GET", &path, None).await?
		} else {
			// The original reply and Run history were committed before the
			// sign-in job was prepared. Repeating either call is idempotent.
			acknowledge(scope, operation.id).await?;
			let body = json!({"operation_id":self.job_id,"profile_id":operation.input["profile_id"],
				"job":{"harness":operation.input["job"]["harness"], "timeout_seconds":HANDOVER_SECONDS + 90,
					"request":{"operation":"authenticate"}}});
			scope.request("POST", JOBS_PATH, Some(body)).await?
		};
		let observed = verify_observation(self.job_id, observed)?;
		self.submitted = true;
		if observed.state.settled() {
			// Commit the receipt outcome before acknowledging it, so an
			// interruption cannot erase proof that sign-in succeeded.
			self.completed = Some(
				matches!(observed.state, State::Completed)
					&& observed
						.reply
						.is_some_and(|reply| reply.status == "authenticated"),
			);
		}
		if matches!(observed.state, State::Absent) {
			finish(operation, false, cancelling, false);
			return Ok(());
		}
		if !cancelling && self.request.is_none() && matches!(observed.state, State::Dispatching) {
			let screen = scope
				.request("GET", &format!("{path}/screen"), None)
				.await?;
			if let Some(token) = screen["token"].as_str() {
				let request = scope
					.open_external_agent_handover(
						operation.id,
						self.job_id,
						operation.input["job"]["harness"].as_str().ok_or_else(|| {
							Error::Invalid("invalid External Agent selection".into())
						})?,
						token,
					)
					.await?;
				self.request = Some(request);
			}
		}
		operation.result["login"] = serde_json::to_value(self)?;
		Ok(())
	}
}

fn finish(
	operation: &mut Snapshot,
	signed_in: bool,
	cancelling: bool,
	termination_confirmed: bool,
) {
	operation.state = if cancelling { "cancelled" } else { "failed" }.into();
	operation.result["status"] = json!(if cancelling {
		"cancelled"
	} else if signed_in {
		"authenticated"
	} else {
		"authentication_required"
	});
	operation.result["sign_in_completed"] = json!(signed_in);
	operation.result["retry_after_sign_in"] =
		json!(signed_in && operation.result["prompt_queued"] == false);
	operation.result["termination_confirmed"] = json!(termination_confirmed);
	if signed_in {
		operation.result["message"] = json!(if operation.result["retry_after_sign_in"] == true {
			"Sign-in completed. The earlier prompt did not reach the adapter. You can send the authorized delegation again."
		} else {
			"Sign-in completed. The earlier prompt was queued. Check its outcome before sending the same work again."
		});
	}
	operation
		.result
		.as_object_mut()
		.expect("operation result")
		.remove("login");
}

pub fn job(result: &Value) -> Option<Uuid> {
	serde_json::from_value::<Login>(result["login"].clone())
		.ok()
		.map(|login| login.job_id)
}
