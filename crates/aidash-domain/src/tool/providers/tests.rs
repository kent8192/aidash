use super::*;
use crate::{
	agent_plugin::{ListedTool, schema_digest},
	consent::CallEffect,
	task::RunKind,
	tool::{Concurrency, Replay, script::fixtures::script},
};
use serde_json::json;

#[test]
fn installing_a_tool_cannot_change_its_operation_or_override_the_run_role() {
	for tool in BuiltinTool::ALL {
		let descriptor = core_descriptor(tool.name()).unwrap();
		let contract = descriptor
			.declared_contract(QualifiedRef::builtin(tool.name()))
			.unwrap();
		assert!(contract.available_to(RunKind::Participant));
		assert!(!contract.available_to(RunKind::Dreaming));
		assert_eq!(
			contract.available_to(RunKind::GoalJudge),
			tool.available_to(RunKind::GoalJudge)
		);
	}
	let mut descriptor = core_descriptor("candidate_submit").unwrap();
	let id = QualifiedRef::builtin("candidate_submit");
	assert!(
		!descriptor
			.declared_contract(id.clone())
			.unwrap()
			.available_to(RunKind::GoalJudge)
	);
	descriptor.provider = "core.tasks@2".into();
	assert!(descriptor.declared_contract(id).is_err());
	let mut command = core_descriptor("shell").unwrap();
	command.lifecycle = None;
	assert!(
		command
			.declared_contract(QualifiedRef::builtin("shell"))
			.is_err()
	);
	let mut stored = serde_json::to_value(command).unwrap();
	stored["effect"] = json!("read_only");
	assert!(serde_json::from_value::<ToolDescriptor>(stored).is_err());
}

#[test]
fn descriptors_can_lower_but_never_raise_provider_concurrency() {
	for name in ["file_read", "memory_lookup"] {
		let id = QualifiedRef::builtin(name);
		let mut read = core_descriptor(name).unwrap();
		let digest = read
			.declared_contract(id.clone())
			.unwrap()
			.digest()
			.unwrap();
		read.narrow.concurrency = Some(Concurrency::Sequential);
		let contract = read.declared_contract(id).unwrap();
		assert_eq!(contract.behavior.concurrency, Concurrency::Sequential);
		assert!(contract.pinned(&digest).unwrap().is_none());
	}
	let mut write = core_descriptor("record_write").unwrap();
	write.narrow.concurrency = Some(Concurrency::SharedRead);
	assert!(
		write
			.declared_contract(QualifiedRef::builtin("record_write"))
			.is_err()
	);
}

fn integration(provider: &str, config: ToolConfig) -> ToolDescriptor {
	ToolDescriptor {
		provider: format!("integration.{provider}@1"),
		operation: "invoke".into(),
		default_alias: "lookup".into(),
		transport: Some(config),
		tier: ToolTier::Integration,
		narrow: Default::default(),
		lifecycle: None,
	}
}

#[test]
fn a_read_requires_the_saved_tool_and_its_current_schema_and_disclosure_still_needs_consent() {
	let id = QualifiedRef {
		id: "lookup".into(),
		version: "1.0.0".into(),
	};
	let mut live = ListedTool {
		name: "get".into(),
		description: None,
		input_schema: json!({"type":"object"}),
	};
	let descriptor = integration(
		"mcp",
		ToolConfig::Mcp {
			endpoint: "https://example.org/mcp".into(),
			tool_name: "get".into(),
			replay: Replay::ReadOnly,
			schema_digest: schema_digest(&live.input_schema),
			idempotency_argument: None,
		},
	);
	assert!(
		!descriptor
			.declared_contract(id.clone())
			.unwrap()
			.replay_safe()
	);
	let read = descriptor.contract_for(id.clone(), Some(&live)).unwrap();
	assert_eq!(read.call_effect(false), CallEffect::KnownRead);
	assert_eq!(read.call_effect(true), CallEffect::Discloses);
	live.input_schema["properties"] = json!({"target":{"type":"string"}});
	assert_eq!(
		descriptor
			.contract_for(id, Some(&live))
			.unwrap()
			.call_effect(false),
		CallEffect::Uncertain
	);
}

#[test]
fn a_script_cannot_claim_builtin_authority_or_replay_an_external_mutation() {
	let mut d = integration(
		"script",
		ToolConfig::Script(script(Replay::Idempotent, &["external:stripe"])),
	);
	let id = QualifiedRef {
		id: "bill".into(),
		version: "1.0.0".into(),
	};
	let c = d.declared_contract(id.clone()).unwrap();
	assert!(!c.replay_safe());
	assert_eq!(c.call_effect(false), CallEffect::Changes);
	d.tier = ToolTier::Builtin;
	assert!(d.declared_contract(id).is_err());
}
