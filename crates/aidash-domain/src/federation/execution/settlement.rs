//! Saved local evidence narrows post-cancellation Home callbacks to settlement.
use crate::{
	Error, RunControl, RunPhase, TaskStatus, run_input::RunInput, run_state::RawRun,
	settlement::SettlementRecord,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Which protocol a Node tells a Home about the end of a Run in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "u64", into = "u64")]
#[schemars(with = "u64")]
pub enum SettlementVersion {
	/// The Home did not advertise the next one. The settlement stays here.
	HomeOnly,
	/// The message carries the settlement this Node froze.
	Frozen,
}

impl SettlementVersion {
	/// The highest version the Home's capability reply names.
	pub fn advertised(capability: &Value) -> Self {
		match capability["settlement_version"].as_u64() {
			Some(version) if version >= u64::from(Self::Frozen) => Self::Frozen,
			_ => Self::HomeOnly,
		}
	}
}

impl From<SettlementVersion> for u64 {
	fn from(version: SettlementVersion) -> Self {
		match version {
			SettlementVersion::HomeOnly => 2,
			SettlementVersion::Frozen => 3,
		}
	}
}

impl TryFrom<u64> for SettlementVersion {
	type Error = Error;
	fn try_from(version: u64) -> crate::Result<Self> {
		match version {
			2 => Ok(Self::HomeOnly),
			3 => Ok(Self::Frozen),
			_ => Err(Error::Invalid("Unsupported settlement version".into())),
		}
	}
}

/// What this Node decided about the end of a Run before it told the Home
/// (ADR 0253 Section 1). Every resend carries the same version and record: the
/// Home may have committed a request whose answer was lost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FrozenSettlement {
	pub version: SettlementVersion,
	pub record: SettlementRecord,
}

impl FrozenSettlement {
	/// What identifies the request that tells the Home. It names the attempt's
	/// settlement and not the Task revision, which the first send may already
	/// have moved on: a resend after a lost answer is the same request.
	pub fn request_key(&self) -> String {
		self.record.id().as_uuid().to_string()
	}

	fn saved(raw: &RawRun) -> Option<Self> {
		serde_json::from_value(raw.context.get("final_settlement")?.clone()).ok()
	}

	/// Put the record into a message to a Home that asked for one.
	pub fn attach(&self, message: &mut Value) -> crate::Result<()> {
		match self.version {
			SettlementVersion::HomeOnly => {}
			SettlementVersion::Frozen => {
				message["settlement_version"] = json!(self.version);
				message["settlement"] = serde_json::to_value(&self.record)
					.map_err(|error| Error::Invalid(error.to_string()))?;
			}
		}
		Ok(())
	}
}

/// These saved continuations have already chosen their outcome. Stop owners
/// must deliver them before replacing pending execution with a terminal state.
pub fn has_saved_continuation(raw: &RawRun) -> bool {
	crate::run_state::decode(raw.metadata.phase, raw.pending.clone()).is_ok_and(|(state, _)| {
		state.failure_delivery() || state.tool().is_ok_and(|tool| tool.finalizing)
	})
}

/// This does not replace Home authorization. The remote owner still checks its
/// original grant, current policy and revision before applying a callback.
pub fn allows(raw: &RawRun, inputs: &[RunInput], operation: &str, data: &Value) -> bool {
	let decoded = crate::run_state::decode(raw.metadata.phase, raw.pending.clone()).ok();
	let completion = raw.context.get("final_completion");
	let completion_key = crate::deliverable::Completion::run_key(
		raw.metadata.id,
		raw.context["completion_attempt"]
			.as_u64()
			.and_then(|attempt| u32::try_from(attempt).ok())
			.unwrap_or_default(),
	);
	let finalizing = decoded
		.as_ref()
		.and_then(|(state, recovery)| state.tool().ok().map(|tool| (tool, recovery)))
		.filter(|(tool, _)| tool.finalizing);
	let saved_failure = decoded.as_ref().and_then(|(state, _)| match state {
		crate::RunState::Waiting(wait) => match wait.as_ref() {
			crate::WaitingState::FailureDelivery { target, .. } => Some(*target),
			_ => None,
		},
		_ => None,
	});
	let terminal = match raw.metadata.phase {
		RunPhase::Completed => Some(TaskStatus::Completed),
		RunPhase::Failed => Some(TaskStatus::Failed),
		RunPhase::Cancelled => Some(TaskStatus::Cancelled),
		_ if saved_failure.is_some() => saved_failure.map(|target| target.task_status()),
		_ if raw.metadata.control == RunControl::Cancelled => Some(TaskStatus::Cancelled),
		_ => None,
	};
	let keys_only = |keys: &[&str]| {
		data.as_object().is_some_and(|object| {
			object.len() == keys.len() && keys.iter().all(|key| object.contains_key(*key))
		})
	};
	let original_run = data["run_id"] == json!(raw.metadata.id);
	let input = inputs.iter().find(|input| {
		data["key"].as_str() == Some(input.idempotency_key.as_str())
			&& data["content"].as_str() == Some(input.content.as_str())
	});
	let exact_input = original_run && input.is_some();
	match operation {
		"run_message_cancelled_attempt" => {
			raw.metadata.control == RunControl::Cancelled
				&& saved_failure == Some(crate::run_state::FailureTarget::Failed)
				&& raw.metadata.causes.ended_by() == Some(crate::run_state::TerminalKind::CouldNot)
				&& keys_only(&["attempt_id"])
				&& data["attempt_id"]
					== json!(
						crate::settlement::AttemptId::for_run(
							raw.metadata.id,
							raw.context["completion_attempt"]
								.as_u64()
								.and_then(|n| u32::try_from(n).ok())
								.unwrap_or_default(),
						)
						.as_uuid()
					)
		}
		"run_message_commit" => {
			exact_input
				&& keys_only(&["run_id", "key", "content", "input_seq"])
				&& data["input_seq"].as_i64() == input.map(|input| input.seq)
		}
		"run_message_reserve" | "run_message_delivery" => {
			exact_input && keys_only(&["run_id", "key", "content"])
		}
		"run_message_release" | "run_message_ack" => {
			original_run
				&& keys_only(&["run_id", "keys"])
				&& data["keys"].as_array().is_some_and(|keys| {
					!keys.is_empty()
						&& keys.iter().all(|key| {
							inputs.iter().any(|input| {
								key.as_str() == Some(input.idempotency_key.as_str())
									&& (operation == "run_message_release"
										|| input.seq <= raw.metadata.observed_input_seq)
							})
						})
				})
		}
		"run_message_terminal_transition" => {
			let version = if data.get("settlement_version").is_some() {
				SettlementVersion::Frozen
			} else {
				SettlementVersion::HomeOnly
			};
			let is_v3 = version == SettlementVersion::Frozen;
			let reason = saved_failure
				.and_then(|target| target.reason())
				.or_else(|| {
					(terminal == Some(TaskStatus::Failed)
						&& raw.metadata.causes.ended_by()
							== Some(crate::run_state::TerminalKind::CouldNot))
					.then(|| crate::goal::TaskOutcome::CouldNot.as_str())
				});
			if let Some(reason) = reason
				&& data["reason"] != reason
			{
				return false;
			}
			let has_reason = reason.is_some();
			let shape: &[&str] = match (is_v3, has_reason) {
				(true, true) => &[
					"key",
					"revision",
					"status",
					"run_id",
					"keys",
					"through_seq",
					"reason",
					"settlement_version",
					"settlement",
				],
				(true, false) => &[
					"key",
					"revision",
					"status",
					"run_id",
					"keys",
					"through_seq",
					"settlement_version",
					"settlement",
				],
				(false, true) => &[
					"key",
					"revision",
					"status",
					"run_id",
					"keys",
					"through_seq",
					"reason",
				],
				(false, false) => &["key", "revision", "status", "run_id", "keys", "through_seq"],
			};
			let settlement_ok = terminal
				.is_some_and(|target| verify_frozen_settlement(raw, version, data, Some(target)));
			original_run
				&& keys_only(shape)
				&& terminal.is_some_and(|target| data["status"] == json!(target))
				&& settlement_ok
				&& FrozenSettlement::saved(raw)
					.is_some_and(|frozen| data["key"] == json!(frozen.request_key()))
				&& data["keys"] == json!([])
				&& data["through_seq"].as_i64()
					== Some(inputs.iter().map(|input| input.seq).max().unwrap_or(0))
				&& data["revision"].as_i64().is_some()
		}
		"run_message_complete" => {
			original_run
				&& finalizing.is_some_and(|(tool, _)| {
					let saved = &tool.abandoning;
					let abandon_ids: Vec<_> = saved.iter().map(|task| task.id).collect();
					let Some(version) = data["settlement_version"]
						.as_u64()
						.and_then(|version| SettlementVersion::try_from(version).ok())
					else {
						return false;
					};
					let shape: &[&str] = match (version, saved.is_empty()) {
						(SettlementVersion::HomeOnly, true) => &[
							"run_id",
							"through_seq",
							"key",
							"completion",
							"settlement_version",
						],
						(SettlementVersion::HomeOnly, false) => &[
							"run_id",
							"through_seq",
							"key",
							"completion",
							"settlement_version",
							"abandon",
						],
						(SettlementVersion::Frozen, true) => &[
							"run_id",
							"through_seq",
							"key",
							"completion",
							"settlement_version",
							"settlement",
						],
						(SettlementVersion::Frozen, false) => &[
							"run_id",
							"through_seq",
							"key",
							"completion",
							"settlement_version",
							"settlement",
							"abandon",
						],
					};
					keys_only(shape)
						&& verify_frozen_settlement(raw, version, data, None)
						&& (saved.is_empty() || data["abandon"] == json!(abandon_ids))
						&& data["key"] == json!(completion_key)
						&& data["through_seq"].as_i64() == Some(tool.included_input_seq)
						&& completion.is_some_and(|saved| saved == &data["completion"])
				})
		}
		// Home::transition_terminal/complete read only their original bound Task.
		"task" => keys_only(&[]) && (terminal.is_some() || finalizing.is_some()),
		"run_message_delivery_capability" => {
			keys_only(&[]) && (!inputs.is_empty() || terminal.is_some() || finalizing.is_some())
		}
		_ => false,
	}
}

/// Whether `data` says what this Node froze about the end of `raw`, in the
/// version it chose then. A frozen settlement is sent verbatim, so its calls
/// and its outcome cannot drift across retries, and never without one.
fn verify_frozen_settlement(
	raw: &RawRun,
	version: SettlementVersion,
	data: &Value,
	expected_status: Option<TaskStatus>,
) -> bool {
	let frozen = match raw.context.get("final_settlement") {
		None | Some(Value::Null) => None,
		Some(value) => match serde_json::from_value::<FrozenSettlement>(value.clone()) {
			Ok(frozen) => Some(frozen),
			Err(_) => return false,
		},
	};
	let frozen = match (version, frozen) {
		(SettlementVersion::HomeOnly, frozen) => {
			return frozen.is_none_or(|frozen| frozen.version == SettlementVersion::HomeOnly);
		}
		(SettlementVersion::Frozen, None) => return false,
		(SettlementVersion::Frozen, Some(frozen)) => frozen,
	};
	let sent = data["settlement_version"].as_u64() == Some(u64::from(version))
		&& serde_json::from_value::<SettlementRecord>(data["settlement"].clone())
			.is_ok_and(|record| record == frozen.record);
	if !sent || frozen.version != version {
		return false;
	}
	let crate::settlement::SettlementOutcome::RunAttempt {
		task_id, run_id, ..
	} = frozen.record.outcome()
	else {
		return false;
	};
	if *run_id != raw.metadata.id || *task_id != raw.metadata.task_id {
		return false;
	}
	expected_status.is_none_or(|expected| {
		crate::settlement::TerminalTransition::from_settlement(frozen.record.clone()).is_ok_and(
			|transition| {
				matches!(
					transition.next_state(),
					crate::settlement::TerminalTargetState::RunAndTask { task_status, .. }
						if task_status == expected
				)
			},
		)
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::run_state::{FailureTarget, RecoveryState, RunState, WaitingState};
	use uuid::Uuid;

	#[rstest::rstest]
	#[case::saved_failure(TaskStatus::Failed, true)]
	#[case::cancellation(TaskStatus::Cancelled, false)]
	#[case::invented_success(TaskStatus::Completed, false)]
	fn saved_failure_delivery_survives_cancel_without_admitting_fresh_commands(
		#[case] target: TaskStatus,
		#[case] allowed: bool,
	) {
		let run = Uuid::from_u128(1);
		let pending = crate::run_state::encode(
			&RunState::Waiting(Box::new(WaitingState::FailureDelivery {
				target: FailureTarget::Failed,
				wake_at: "2030-01-01T00:00:00Z".parse().unwrap(),
				last_delivery_error: Some("retry delivery".into()),
			})),
			&RecoveryState::default(),
		)
		.unwrap();
		let mut raw: RawRun = serde_json::from_value(json!({
			"id":run,"task_id":Uuid::from_u128(2),"thread_id":Uuid::from_u128(3),
			"node":"brave-otter-k3m9q2xa","home_node":"aidash://home/brave-otter-k3m9q2xa",
			"agent_id":"producer","agent_version":"1","phase":"WAITING","control":"CANCELLED",
			"step":3,"revision":7,"observed_input_seq":0,"ledger_worker_ready":true,"error":"saved failure",
			"lease_owner":null,"updated_at":"2030-01-01T00:00:00Z",
			"context":crate::context::Context::default(),"pending":pending
		}))
		.unwrap();
		let frozen = FrozenSettlement {
			version: SettlementVersion::HomeOnly,
			record: sample_settlement(
				Uuid::from_u128(2),
				run,
				crate::settlement::RunDisposition::Failed {
					failure: crate::settlement::BoundaryFailure::Provider(
						crate::settlement::ProviderFailureCode::SummaryStageRejected,
					),
				},
				vec![],
			),
		};
		let mut data = json!({
			"key":frozen.request_key(),"revision":4,"status":target,"run_id":run,"keys":[],
			"through_seq":0
		});
		// The request identity is saved before the first send.
		assert!(!allows(&raw, &[], "run_message_terminal_transition", &data));
		raw.context["final_settlement"] = json!(frozen);
		assert_eq!(
			allows(&raw, &[], "run_message_terminal_transition", &data),
			allowed
		);
		raw.metadata
			.causes
			.end(crate::run_state::TerminalCause::failed(
				crate::run_state::TerminalKind::CouldNot,
				"private",
			));
		data["reason"] = json!("private");
		assert!(!allows(&raw, &[], "run_message_terminal_transition", &data));
		data["reason"] = json!("could_not");
		assert_eq!(
			allows(&raw, &[], "run_message_terminal_transition", &data),
			allowed
		);
		data["run_id"] = json!(Uuid::from_u128(9));
		assert!(!allows(&raw, &[], "run_message_terminal_transition", &data));
		assert!(!allows(
			&raw,
			&[],
			"message",
			&json!({"content":"new work"})
		));
	}

	/// A Run whose completion is saved, with the Tasks it abandons.
	fn finalizing_run(text: &str, abandoning: Vec<crate::unassigned::UnassignedTask>) -> RawRun {
		let run = Uuid::from_u128(1);
		let state = RunState::ToolCall(Box::new(crate::run_state::ToolCallState {
			response: crate::provider::ModelResponse {
				text: text.into(),
				..Default::default()
			},
			included_input_seq: 4,
			finalizing: true,
			abandoning,
			..Default::default()
		}));
		let pending = crate::run_state::encode(&state, &RecoveryState::default()).unwrap();
		serde_json::from_value(json!({
			"id":run,"task_id":Uuid::from_u128(2),"thread_id":Uuid::from_u128(3),
			"node":"brave-otter-k3m9q2xa","home_node":"aidash://home/brave-otter-k3m9q2xa",
			"agent_id":"producer","agent_version":"1","phase":"TOOL_CALL","control":"CANCELLED",
			"step":3,"revision":7,"observed_input_seq":0,"ledger_worker_ready":true,"error":null,
			"lease_owner":null,"updated_at":"2030-01-01T00:00:00Z",
			"context":{"final_completion": crate::deliverable::Completion::new(
				Uuid::from_u128(2), &format!("{run}:complete"), text.to_owned(), None,
			)},"pending":pending
		}))
		.unwrap()
	}

	fn task(n: u128) -> crate::unassigned::UnassignedTask {
		crate::unassigned::UnassignedTask {
			id: Uuid::from_u128(n),
			title: format!("Task {n}"),
			abandonable: true,
			handed_over: false,
		}
	}

	fn completion(text: &str, abandon: Option<Vec<Uuid>>) -> Value {
		let mut data = json!({
			"run_id":Uuid::from_u128(1),"through_seq":4,"key":format!("{}:complete", Uuid::from_u128(1)),
			"settlement_version":2,"completion":crate::deliverable::Completion::new(Uuid::from_u128(2), &format!("{}:complete", Uuid::from_u128(1)), text.to_owned(), None)
		});
		if let Some(abandon) = abandon {
			data["abandon"] = json!(abandon);
		}
		data
	}

	#[test]
	fn a_saved_completion_without_abandonment_keeps_its_exact_shape() {
		let raw = finalizing_run("Done.", vec![]);
		let complete = |data: &Value| allows(&raw, &[], "run_message_complete", data);
		assert!(complete(&completion("Done.", None)));
		// An invented abandonment is refused when none was saved.
		assert!(!complete(&completion(
			"Done.",
			Some(vec![Uuid::from_u128(5)])
		)));
		assert!(!complete(&completion("Done.", Some(vec![]))));
	}

	#[test]
	fn a_saved_completion_with_abandonment_accepts_exactly_its_list_and_answer() {
		let saved = vec![task(5), task(6)];
		let raw = finalizing_run("Done.", saved.clone());
		let complete = |data: &Value| allows(&raw, &[], "run_message_complete", data);
		let ids = vec![Uuid::from_u128(5), Uuid::from_u128(6)];
		assert!(complete(&completion("Done.", Some(ids.clone()))));
		// The Home names the Tasks; the executing Node may not add that itself.
		let mut named = completion("Done.", Some(ids.clone()));
		named["completion"]["report"] =
			json!([crate::unassigned::abandoned_report(&saved).unwrap()]);
		assert!(!complete(&named));
		// Neither is a missing list, a wrong list, an extra Task or another order.
		assert!(!complete(&completion("Done.", None)));
		assert!(!complete(&completion(
			"Done.",
			Some(vec![Uuid::from_u128(5)])
		)));
		assert!(!complete(&completion(
			"Done.",
			Some(vec![Uuid::from_u128(5), Uuid::from_u128(7)])
		)));
		assert!(!complete(&completion("Done.", Some(vec![ids[1], ids[0]]))));
		assert!(!complete(&completion(
			"Done.",
			Some(vec![ids[0], ids[1], Uuid::from_u128(8)])
		)));
		// Nor a wrong artifact for the right list.
		assert!(!complete(&completion(
			"Done. Everything else is abandoned too.",
			Some(ids)
		)));
	}

	#[test]
	fn an_empty_saved_list_leaves_the_state_bytes_unchanged() {
		let raw = finalizing_run("Done.", vec![]);
		assert!(!raw.pending.to_string().contains("abandoning"));
		let raw = finalizing_run("Done.", vec![task(5)]);
		assert!(raw.pending.to_string().contains("abandoning"));
		assert_eq!(raw.pending["requires"], json!(["unassigned_abandonment"]));
	}

	fn sample_settlement(
		task_id: Uuid,
		run_id: Uuid,
		disposition: crate::settlement::RunDisposition,
		unrecorded_calls: Vec<crate::settlement::UnrecordedCallRecord>,
	) -> crate::settlement::SettlementRecord {
		crate::settlement::SettlementRecord::new(
			crate::settlement::SettlementId::from_uuid(Uuid::from_u128(10)),
			crate::settlement::SettlementOutcome::RunAttempt {
				task_id,
				run_id,
				attempt_id: crate::settlement::AttemptId::from_uuid(Uuid::from_u128(11)),
				disposition,
			},
			vec![],
			vec![],
			unrecorded_calls,
			None,
			"2030-01-01T00:00:00Z".parse().unwrap(),
		)
		.unwrap()
	}

	#[rstest::rstest]
	#[case::before_v3(json!({"protocol":2}), SettlementVersion::HomeOnly)]
	#[case::same(json!({"protocol":2,"settlement_version":3}), SettlementVersion::Frozen)]
	#[case::newer(json!({"protocol":2,"settlement_version":4}), SettlementVersion::Frozen)]
	#[case::unreadable(json!({"protocol":2,"settlement_version":"3"}), SettlementVersion::HomeOnly)]
	fn a_home_gets_the_frozen_settlement_only_when_it_advertised_it(
		#[case] capability: Value,
		#[case] expected: SettlementVersion,
	) {
		assert_eq!(SettlementVersion::advertised(&capability), expected);
	}

	#[test]
	fn settlement_v3_verifies_frozen_record_and_unrecorded_calls_on_completion() {
		let mut raw = finalizing_run("Done.", vec![]);
		let call = crate::settlement::UnrecordedCallRecord {
			invocation_id: Uuid::from_u128(42),
			tool: "workspace_write".into(),
			moved_on: false,
		};
		let frozen = sample_settlement(
			Uuid::from_u128(2),
			Uuid::from_u128(1),
			crate::settlement::RunDisposition::Completed { verdict_ref: None },
			vec![call.clone()],
		);
		raw.context["final_settlement"] = json!({"version":3,"record":frozen});
		let mut data = completion("Done.", None);
		data["settlement_version"] = json!(3);
		data["settlement"] = json!(frozen);
		assert!(allows(&raw, &[], "run_message_complete", &data));

		// Dropping or mutating frozen unrecorded_calls must be rejected.
		let tampered = sample_settlement(
			Uuid::from_u128(2),
			Uuid::from_u128(1),
			crate::settlement::RunDisposition::Completed { verdict_ref: None },
			vec![],
		);
		let mut tampered_data = data.clone();
		tampered_data["settlement"] = json!(tampered);
		assert!(!allows(&raw, &[], "run_message_complete", &tampered_data));

		// The version is part of what was frozen: it is never lowered, and a
		// record is never sent to a Home that did not ask for one.
		let mut lowered = completion("Done.", None);
		assert!(!allows(&raw, &[], "run_message_complete", &lowered));
		raw.context["final_settlement"]["version"] = json!(2);
		assert!(allows(&raw, &[], "run_message_complete", &lowered));
		assert!(!allows(&raw, &[], "run_message_complete", &data));
		lowered["settlement"] = json!(frozen);
		assert!(!allows(&raw, &[], "run_message_complete", &lowered));

		// Nothing frozen, nothing to send.
		raw.context["final_settlement"] = Value::Null;
		assert!(!allows(&raw, &[], "run_message_complete", &data));
		raw.context["final_settlement"] = json!({"version":3,"record":frozen});

		// Unsupported settlement version is rejected.
		let mut v4_data = data;
		v4_data["settlement_version"] = json!(4);
		assert!(!allows(&raw, &[], "run_message_complete", &v4_data));
	}

	#[test]
	fn settlement_v3_verifies_frozen_record_on_terminal_failure_callback() {
		let run = Uuid::from_u128(1);
		let task = Uuid::from_u128(2);
		let pending = crate::run_state::encode(
			&RunState::Waiting(Box::new(WaitingState::FailureDelivery {
				target: FailureTarget::Failed,
				wake_at: "2030-01-01T00:00:00Z".parse().unwrap(),
				last_delivery_error: Some("retry delivery".into()),
			})),
			&RecoveryState::default(),
		)
		.unwrap();
		let frozen = sample_settlement(
			task,
			run,
			crate::settlement::RunDisposition::Failed {
				failure: crate::settlement::BoundaryFailure::Provider(
					crate::settlement::ProviderFailureCode::SummaryStageRejected,
				),
			},
			vec![crate::settlement::UnrecordedCallRecord {
				invocation_id: Uuid::from_u128(99),
				tool: "shell".into(),
				moved_on: false,
			}],
		);
		let raw: RawRun = serde_json::from_value(json!({
			"id":run,"task_id":task,"thread_id":Uuid::from_u128(3),
			"node":"brave-otter-k3m9q2xa","home_node":"aidash://home/brave-otter-k3m9q2xa",
			"agent_id":"producer","agent_version":"1","phase":"WAITING","control":"CANCELLED",
			"step":3,"revision":7,"observed_input_seq":0,"ledger_worker_ready":true,"error":"saved failure",
			"lease_owner":null,"lease_until":null,"updated_at":"2030-01-01T00:00:00Z",
			"context":{"final_settlement":{"version":3,"record":frozen}},"pending":pending
		}))
		.unwrap();
		let data = json!({
			"key": frozen.id(),
			"revision": 4,
			"status": TaskStatus::Failed,
			"run_id": run,
			"keys": [],
			"through_seq": 0,
			"settlement_version": 3,
			"settlement": frozen,
		});
		assert!(allows(&raw, &[], "run_message_terminal_transition", &data));

		// A resend is the same request, whatever revision the Task has by now.
		let mut resent = data.clone();
		resent["revision"] = json!(9);
		assert!(allows(
			&raw,
			&[],
			"run_message_terminal_transition",
			&resent
		));
		resent["key"] = json!(Uuid::from_u128(11));
		assert!(!allows(
			&raw,
			&[],
			"run_message_terminal_transition",
			&resent
		));

		// Mismatched terminal status is rejected.
		let mut wrong_status = data.clone();
		wrong_status["status"] = json!(TaskStatus::Cancelled);
		assert!(!allows(
			&raw,
			&[],
			"run_message_terminal_transition",
			&wrong_status
		));

		// Mutating frozen unrecorded_calls is rejected.
		let without_call = sample_settlement(
			task,
			run,
			crate::settlement::RunDisposition::Failed {
				failure: crate::settlement::BoundaryFailure::Provider(
					crate::settlement::ProviderFailureCode::SummaryStageRejected,
				),
			},
			vec![],
		);
		let mut tampered = data;
		tampered["settlement"] = json!(without_call);
		assert!(!allows(
			&raw,
			&[],
			"run_message_terminal_transition",
			&tampered
		));
	}
}
