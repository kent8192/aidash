//! Home-side validation, narrow authority binding, and replay for cross-Node delivery tools (ADR 0212).
use super::commands::Input;
use super::*;
use crate::apps::identity::repositories::remote_commands::{persist_replay, previous_replay};
use crate::authorization::execution::conductor::work_queues::deliveries;
use aidash_application::federation::inbound::Admitted;
use aidash_domain::{
	TaskStatus,
	federation::tool_lists::FederationToolRequest,
	topology::work_queue::delivery::{
		Action as RemoteDeliveryDecisionKind, Reason as RemoteDeliveryReason,
	},
};
use serde::Deserialize;
use serde_json::json;
pub(crate) const READ_OPERATION: &str = "queue_delivery_read";
pub(crate) const ASK_OPERATION: &str = "queue_delivery_ask";
pub(crate) const DECIDE_OPERATION: &str = "queue_delivery_decide";
const MAX_EXPLANATION_CHARS: usize = 1024;
const MAX_KEY_CHARS: usize = 512;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DecideArgs {
	pub delivery_ref: Uuid,
	pub expected_version: u64,
	pub decision: RemoteDeliveryDecisionKind,
	pub reason: Option<RemoteDeliveryReason>,
	pub explanation: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawReadPayload {
	delivery_ref: Uuid,
	#[serde(default)]
	run_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDecideArgs {
	delivery_ref: Uuid,
	expected_version: u64,
	decision: RemoteDeliveryDecisionKind,
	#[serde(default)]
	reason: Option<RemoteDeliveryReason>,
	#[serde(default)]
	explanation: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDecideCommand {
	delivery_ref: Uuid,
	expected_version: u64,
	decision: RemoteDeliveryDecisionKind,
	#[serde(default)]
	reason: Option<RemoteDeliveryReason>,
	#[serde(default)]
	explanation: Option<String>,
	#[serde(default)]
	key: Option<String>,
	#[serde(default)]
	run_id: Option<Uuid>,
}

struct DecideCommand {
	args: DecideArgs,
	key: String,
	run_id: Option<Uuid>,
}

enum ParsedCommand {
	Read {
		delivery_ref: Uuid,
		run_id: Option<Uuid>,
	},
	Decide(DecideCommand),
}

fn validate_decide_args(
	delivery_ref: Uuid,
	expected_version: u64,
	decision: RemoteDeliveryDecisionKind,
	reason: Option<RemoteDeliveryReason>,
	explanation: Option<String>,
) -> Result<DecideArgs> {
	if let Some(text) = &explanation
		&& text.chars().count() > MAX_EXPLANATION_CHARS
	{
		return Err(crate::Error::Invalid(format!(
			"explanation must be at most {MAX_EXPLANATION_CHARS} characters"
		)));
	}
	Ok(DecideArgs {
		delivery_ref,
		expected_version,
		decision,
		reason,
		explanation,
	})
}

/// Validates tool call `key` used as the durable operation idempotency key for `queue_delivery_decide`.
pub(crate) fn validate_decision_key(key: &str) -> Result<&str> {
	if key.trim().is_empty() || key.chars().count() > MAX_KEY_CHARS {
		return Err(crate::Error::Invalid(
			"queue_delivery_decide requires a non-empty key up to 512 characters".into(),
		));
	}
	Ok(key)
}

/// Parses and validates raw tool arguments for `queue_delivery_decide` prior to forwarding.
pub(crate) fn parse_decide_args(data: &Value) -> Result<DecideArgs> {
	let raw: RawDecideArgs = serde_json::from_value(data.clone())
		.map_err(|error| crate::Error::Invalid(error.to_string()))?;
	validate_decide_args(
		raw.delivery_ref,
		raw.expected_version,
		raw.decision,
		raw.reason,
		raw.explanation,
	)
}

fn parse_command(operation: &str, data: &Value) -> Result<ParsedCommand> {
	match operation {
		ASK_OPERATION => Err(crate::Error::ToolRefused(
			aidash_domain::coordination::call::CallRefusal::CrossNodeUnsupported.refused(),
		)),
		READ_OPERATION => {
			let raw: RawReadPayload = serde_json::from_value(data.clone())
				.map_err(|error| crate::Error::Invalid(error.to_string()))?;
			Ok(ParsedCommand::Read {
				delivery_ref: raw.delivery_ref,
				run_id: raw.run_id,
			})
		}
		DECIDE_OPERATION => {
			let raw: RawDecideCommand = serde_json::from_value(data.clone())
				.map_err(|error| crate::Error::Invalid(error.to_string()))?;
			let key = raw
				.key
				.ok_or_else(|| crate::Error::Invalid("decision key is required".into()))?;
			validate_decision_key(&key)?;
			let args = validate_decide_args(
				raw.delivery_ref,
				raw.expected_version,
				raw.decision,
				raw.reason,
				raw.explanation,
			)?;
			Ok(ParsedCommand::Decide(DecideCommand {
				args,
				key,
				run_id: raw.run_id,
			}))
		}
		_ => Err(crate::Error::Invalid(format!(
			"unsupported remote delivery operation: {operation}"
		))),
	}
}

fn decide_digest(command: &DecideCommand) -> String {
	crate::registry::digest(&json!({
		"delivery_ref": command.args.delivery_ref,
		"expected_version": command.args.expected_version,
		"decision": command.args.decision,
		"reason": command.args.reason,
		"explanation": command.args.explanation,
	}))
}

fn check_run_binding(run_id: Option<Uuid>, admission_id: Uuid) -> Result<()> {
	if run_id.is_some_and(|id| id != admission_id) {
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	Ok(())
}

/// Executes a cross-Node `queue_delivery_read` or `queue_delivery_decide` command against the
/// live grant lease, admission binding, source Task, and executing Node/Agent actor.
/// Introduces no new read grants (`authorization_remote_grant_reads` / `authorization_remote_outputs`).
pub(crate) async fn handle(
	access: &mut Access,
	f: &Federation,
	admitted: &Admitted,
	description: &Description,
	request: Option<&FederationToolRequest>,
	input: &Input,
) -> Result<Value> {
	let parsed = parse_command(&input.operation, &input.data)?;
	// Acting::Node calls arrive without a mapped subject; when one is mapped it must match the grant root.
	if let Some(subject) = admitted.subject()
		&& subject != description.source_subject
	{
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let supplied_run = match &parsed {
		ParsedCommand::Read { run_id, .. } => *run_id,
		ParsedCommand::Decide(cmd) => cmd.run_id,
	};
	check_run_binding(supplied_run, input.admission_id)?;

	let binding =
		super::binding(access, input.grant_id)
			.await?
			.ok_or(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
	if binding.admission_id != input.admission_id || binding.task_id != description.task.id {
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let task = access.task_read(binding.task_id).await?;
	let node = admitted.sender.to_string();
	let agent = &description.inspection.agent;
	let actor = aidash_domain::agent_subject(&node, &agent.id, &agent.version);
	if task.owner.as_deref().is_some_and(|saved| saved != actor) {
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}

	let route = description
		.node_handoff
		.as_ref()
		.ok_or(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	let id = match &parsed {
		ParsedCommand::Read { delivery_ref, .. } => *delivery_ref,
		ParsedCommand::Decide(cmd) => cmd.args.delivery_ref,
	};
	if !route.delivery_refs.contains(&id) || route.path.last().is_none_or(|n| n.to_string() != node)
	{
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	// Do not disclose which tools the Home requested to a caller without
	// this admission and this delivery in the original handoff.
	if let Some(reach) = aidash_domain::tool::builtin_reach(&input.operation) {
		aidash_application::authorization::peer::tool_request::require_requested_key(
			request,
			reach,
			&input.operation,
		)?;
	}
	let (card, mut state) = deliveries::remote_state(
		access,
		task.id,
		id,
		matches!(&parsed, ParsedCommand::Read { .. }),
	)
	.await?;
	let result = match parsed {
		ParsedCommand::Read { delivery_ref, .. } => {
			crate::authorization::peer::with_access_under_lease(
				access,
				f,
				admitted,
				async |access, mapped| {
					deliveries::remote_read(access, mapped, &state, delivery_ref).await
				},
			)
			.await?
		}
		ParsedCommand::Decide(cmd) => {
			let request_key = format!("{DECIDE_OPERATION}:{}", cmd.key);
			let digest = decide_digest(&cmd);
			if let Some((saved_digest, saved_result)) =
				previous_replay(access, input.grant_id, &request_key).await?
			{
				if saved_digest != digest {
					return Err(crate::Error::Conflict(
						"remote command key binds different input".into(),
					));
				}
				saved_result
			} else {
				if matches!(
					task.status,
					TaskStatus::Completed
						| TaskStatus::Failed
						| TaskStatus::Cancelled
						| TaskStatus::Abandoned
				) {
					return Err(crate::Error::Conflict("remote task is terminal".into()));
				}
				let payload = json!({"delivery_ref":id,"expected_version":cmd.args.expected_version,
                    "decision":cmd.args.decision,"reason":cmd.args.reason,"explanation":cmd.args.explanation});
				let value = crate::authorization::peer::with_access_under_lease(
					access,
					f,
					admitted,
					async |access, mapped| {
						deliveries::apply_decision(access, Some(mapped), f, &mut state, &payload)
							.await
					},
				)
				.await?;
				state.persist_in(&mut **access.tx, card).await?;
				persist_replay(
					access,
					input.grant_id,
					task.id,
					&request_key,
					&digest,
					&value,
				)
				.await?;
				value
			}
		}
	};

	if !crate::authorization::remote::live(access, input.grant_id).await? {
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	Ok(result)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn wire_read_payload_validates_strictly() {
		let id = Uuid::new_v4();
		assert!(matches!(
			parse_command(READ_OPERATION, &json!({"delivery_ref": id})),
			Ok(ParsedCommand::Read {
				delivery_ref,
				run_id: None
			}) if delivery_ref == id
		));
		assert!(matches!(
			parse_command(READ_OPERATION, &json!({"delivery_ref": id, "extra": true})),
			Err(crate::Error::Invalid(_))
		));
		assert!(matches!(
			parse_command(READ_OPERATION, &json!({"delivery_ref": "not-a-uuid"})),
			Err(crate::Error::Invalid(_))
		));
	}

	#[test]
	fn wire_decide_args_and_command_validate_constraints() {
		let id = Uuid::new_v4();
		let parsed = parse_decide_args(&json!({
			"delivery_ref": id,
			"expected_version": 0,
			"decision": "reject",
			"reason": "unconfirmed_reply",
			"explanation": "ask reply missing work_return"
		}))
		.unwrap();
		assert_eq!(parsed.delivery_ref, id);
		assert_eq!(parsed.expected_version, 0);
		assert_eq!(parsed.decision, RemoteDeliveryDecisionKind::Reject);
		assert_eq!(parsed.reason, Some(RemoteDeliveryReason::UnconfirmedReply));

		assert!(matches!(
			parse_decide_args(&json!({
				"delivery_ref": id,
				"expected_version": -1,
				"decision": "accept"
			})),
			Err(crate::Error::Invalid(_))
		));
		assert!(matches!(
			parse_decide_args(&json!({
				"delivery_ref": id,
				"expected_version": 1,
				"decision": "approve"
			})),
			Err(crate::Error::Invalid(_))
		));
		assert!(matches!(
			parse_decide_args(&json!({
				"delivery_ref": id,
				"expected_version": 1,
				"decision": "reject",
				"reason": "invented"
			})),
			Err(crate::Error::Invalid(_))
		));
		let too_long = "x".repeat(MAX_EXPLANATION_CHARS + 1);
		assert!(matches!(
			parse_decide_args(&json!({
				"delivery_ref": id,
				"expected_version": 1,
				"decision": "hold",
				"explanation": too_long
			})),
			Err(crate::Error::Invalid(_))
		));
		assert!(matches!(
			parse_command(
				DECIDE_OPERATION,
				&json!({
					"delivery_ref": id,
					"expected_version": 1,
					"decision": "accept",
					"key": "  "
				})
			),
			Err(crate::Error::Invalid(_))
		));
		assert!(matches!(
			parse_command(
				DECIDE_OPERATION,
				&json!({
					"delivery_ref": id,
					"expected_version": 1,
					"decision": "accept"
				})
			),
			Err(crate::Error::Invalid(_))
		));
		let ok = parse_command(
			DECIDE_OPERATION,
			&json!({
				"delivery_ref": id,
				"expected_version": 2,
				"decision": "hold",
				"reason": "human_review",
				"explanation": "ぁ".repeat(MAX_EXPLANATION_CHARS),
				"key": "call-1"
			}),
		);
		assert!(ok.is_ok());
	}
}
