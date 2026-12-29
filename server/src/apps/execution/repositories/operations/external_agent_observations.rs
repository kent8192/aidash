//! Operational metadata for a committed External Agent state transition.

use aidash_domain::capabilities::operations::OperationState;
use aidash_domain::capabilities::operations::reconciliation::Snapshot;
use uuid::Uuid;

pub(super) fn phase(operation: &Snapshot) -> &'static str {
	match operation.state {
		OperationState::Prepared => "prepared",
		OperationState::Submitted => "submitted",
		OperationState::Running => match operation.result["status"].as_str() {
			Some("authentication_required") => "waiting_for_sign_in",
			Some("uncertain") => "recovering_history",
			_ => "running",
		},
		OperationState::Cancelling => "cancelling",
		OperationState::Completed => "completed",
		OperationState::Cancelled | OperationState::Withdrawn => "interrupted",
		OperationState::Uncertain => "unknown",
		OperationState::Failed => match operation.result["status"].as_str() {
			Some("allowance_exhausted") => "allowance_exhausted",
			Some("authenticated") => "signed_in",
			Some("authentication_required") => "sign_in_required",
			Some("anthropic_api_key_required" | "anthropic_api_key_rejected") => {
				"anthropic_api_key_required"
			}
			_ => "failed",
		},
	}
}

pub(super) struct Transition {
	delegation: Uuid,
	exchange: Uuid,
	run: Uuid,
	product: &'static str,
	previous: &'static str,
	current: &'static str,
	adapter_version: Option<String>,
	model: Option<String>,
	reason: Option<String>,
	first_response_ms: Option<u64>,
	turn_ms: Option<u64>,
}

impl Transition {
	pub(super) fn new(operation: &Snapshot, previous: &'static str, current: &'static str) -> Self {
		let result = &operation.result;
		let identifier = |key: &str| {
			result[key]
				.as_str()
				.filter(|value| {
					!value.is_empty()
						&& value.len() <= 96
						&& value.bytes().all(|c| {
							c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_' | b'/')
						})
				})
				.map(str::to_owned)
		};
		let product = aidash_application::external_agent::metric_product(
			operation.input["job"]["harness"].as_str(),
		);
		Self {
			delegation: operation.input["delegation_id"]
				.as_str()
				.and_then(|id| Uuid::parse_str(id).ok())
				.unwrap_or(operation.id),
			exchange: operation.id,
			run: operation.run_id,
			product,
			previous,
			current,
			adapter_version: identifier("agent_version"),
			model: identifier("model"),
			reason: identifier("stop_reason"),
			first_response_ms: result["turn_observation"]["first_response_ms"].as_u64(),
			turn_ms: result["turn_observation"]["turn_ms"].as_u64(),
		}
	}

	pub(super) fn record(self) {
		tracing::info!(
			delegation_id = %self.delegation,
			exchange_id = %self.exchange,
			run_id = %self.run,
			product = self.product,
			previous = self.previous,
			state = self.current,
			adapter_version = self.adapter_version.as_deref(),
			model = self.model.as_deref(),
			reason = self.reason.as_deref(),
			first_response_ms = self.first_response_ms,
			turn_ms = self.turn_ms,
			"External Agent operation transitioned"
		);
		let outcome = match self.current {
			"completed" => "completed",
			"interrupted" => "interrupted",
			"unknown" => "unknown",
			"failed"
			| "allowance_exhausted"
			| "sign_in_required"
			| "signed_in"
			| "anthropic_api_key_required" => "failed",
			_ => return,
		};
		let model = aidash_application::external_agent::metric_model_family(self.model.as_deref());
		metrics::counter!("aidash_external_agent_exchanges_total", "product" => self.product,
			"model" => model, "outcome" => outcome)
		.increment(1);
		if let Some(elapsed) = self.first_response_ms {
			metrics::histogram!("aidash_external_agent_first_response_seconds", "product" => self.product,
				"model" => model, "outcome" => outcome)
				.record(elapsed as f64 / 1000.0);
		}
		if let Some(elapsed) = self.turn_ms {
			metrics::histogram!("aidash_external_agent_turn_seconds", "product" => self.product,
				"model" => model, "outcome" => outcome)
			.record(elapsed as f64 / 1000.0);
		}
	}
}
