use super::*;
use crate::{Result, ports::execution::ExecutionTool};
use aidash_domain::{
	Run,
	provider::ToolSpec,
	tool::{
		ToolContract, builtin_contract,
		concurrency::{OutputKind, Resource, ResourceClaim},
	},
};
use async_trait::async_trait;
use rstest::rstest;
use serde_json::Value;
use std::sync::Arc;

struct Fake {
	contract: ToolContract,
	claims: Option<Vec<ResourceClaim>>,
	output_bytes: usize,
}
#[async_trait]
impl ExecutionTool for Fake {
	fn agent_result(
		&self,
		receipt: Value,
		replay_safe: bool,
	) -> aidash_domain::agent_result::AgentResult {
		aidash_domain::agent_result::AgentResult::from_untyped(receipt, replay_safe)
	}
	fn specification(&self) -> ToolSpec {
		unreachable!("planning never reads specifications")
	}
	fn contract(&self) -> ToolContract {
		self.contract.clone()
	}
	fn replay_safe(&self) -> bool {
		self.contract.replay_safe()
	}
	async fn invoke(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Run,
		_: Value,
		_: &str,
	) -> Result<Value> {
		unreachable!("planning never dispatches")
	}
	fn concurrent_call(&self, input: &Value) -> Option<ConcurrentCall> {
		if self.contract.behavior.concurrency
			== aidash_domain::tool::concurrency::Concurrency::MemoryEdit
		{
			use aidash_domain::tool::concurrency::{ReadCeilings, core_call};
			return core_call(
				"memory_amend",
				input,
				ReadCeilings {
					read_bytes: 1024,
					search_bytes: 1024,
				},
			);
		}
		self.claims.clone().map(|claims| ConcurrentCall {
			claims,
			output_bytes: self.output_bytes,
			output: OutputKind::Text,
		})
	}
}

fn tools() -> Tools {
	let mut tools = Tools::new();
	let mut add = |name: &str, operation: &str, claims| {
		tools.insert(
			name.into(),
			Arc::new(Fake {
				contract: builtin_contract(operation).unwrap(),
				claims,
				output_bytes: 64,
			}) as Arc<dyn ExecutionTool>,
		);
	};
	add(
		"read",
		"file_read",
		Some(vec![ResourceClaim::shared(Resource::WorkingArea)]),
	);
	add(
		"list",
		"skill_list",
		Some(vec![ResourceClaim::shared(Resource::PinnedSkills)]),
	);
	add(
		"load",
		"skill_load",
		Some(vec![
			ResourceClaim::exclusive(Resource::WorkingArea),
			ResourceClaim::exclusive(Resource::PinnedSkills),
		]),
	);
	add("edit", "memory_amend", None);
	add("media", "file_read", None);
	add(
		"patch",
		"apply_patch",
		Some(vec![ResourceClaim::shared(Resource::WorkingArea)]),
	);
	add(
		"message",
		"workspace_read",
		Some(vec![ResourceClaim::shared(Resource::WorkingArea)]),
	);
	tools
}

fn calls(names: &[&str]) -> Vec<ToolCall> {
	names
		.iter()
		.enumerate()
		.map(|(index, name)| ToolCall {
			id: format!("call-{index}"),
			name: (*name).into(),
			arguments: json!({}),
		})
		.collect()
}

const ROOMY: BatchBudget = BatchBudget {
	request_tokens: 0,
	request_window: 1_000_000,
};

#[rstest]
#[case(&["read", "read", "list"], 0, 8, 3)]
#[case(&["read", "read", "read"], 0, 2, 2)]
#[case(&["read", "read"], 0, 1, 0)]
#[case(&["patch", "read", "read", "read"], 0, 8, 0)]
#[case(&["patch", "read", "read", "read"], 1, 8, 4)]
#[case(&["read", "patch", "read", "read"], 0, 8, 0)]
#[case(&["read", "read", "patch", "read", "read"], 0, 8, 2)]
#[case(&["read", "load", "list", "read"], 0, 8, 0)]
#[case(&["list", "list", "load", "read"], 0, 8, 2)]
#[case(&["load", "load"], 0, 8, 0)]
#[case(&["read", "media", "read"], 0, 8, 0)]
#[case(&["read", "message", "read"], 0, 8, 0)]
#[case(&["read", "absent", "read"], 0, 8, 0)]
fn batches_are_contiguous_conflict_free_and_within_the_ceiling(
	#[case] names: &[&str],
	#[case] cursor: usize,
	#[case] ceiling: usize,
	#[case] end: usize,
) {
	let expected = if end == 0 { cursor } else { end };
	let calls = calls(names);
	let tools = tools();
	let planned = plan_tool_batch(
		&Context::default(),
		&calls,
		cursor,
		&tools,
		None,
		ceiling,
		ROOMY,
	);
	assert_eq!(planned, expected);
	// Planning is a pure function of the same durable inputs.
	assert_eq!(
		plan_tool_batch(
			&Context::default(),
			&calls,
			cursor,
			&tools,
			None,
			ceiling,
			ROOMY
		),
		planned
	);
}

#[rstest]
#[case::every_bound_tool(None, 3)]
#[case::all_exposed(Some(&["read", "list"][..]), 3)]
#[case::later_call_hidden(Some(&["read"][..]), 2)]
#[case::first_call_hidden(Some(&["list"][..]), 0)]
fn calls_outside_the_request_exposure_set_end_the_batch(
	#[case] exposed: Option<&[&str]>,
	#[case] end: usize,
) {
	let calls = calls(&["read", "read", "list"]);
	let exposed: Option<BTreeSet<String>> =
		exposed.map(|aliases| aliases.iter().map(|alias| (*alias).to_owned()).collect());
	let planned = plan_tool_batch(
		&Context::default(),
		&calls,
		0,
		&tools(),
		exposed.as_ref(),
		8,
		ROOMY,
	);
	assert_eq!(planned, end);
}

#[test]
fn worst_case_result_encoding_must_fit_beside_later_call_reserves() {
	let calls = calls(&["read", "read", "read", "patch"]);
	let tools = tools();
	let mut context = Context::default();
	context.push(ContextEvent::Assistant {
		epoch: 1,
		text: String::new(),
		calls: calls.iter().map(|call| call.id.clone()).collect(),
		reasoning: None,
		provider_activity: vec![],
	});
	let planned = |request_tokens, request_window| {
		plan_tool_batch(
			&context,
			&calls,
			0,
			&tools,
			None,
			8,
			BatchBudget {
				request_tokens,
				request_window,
			},
		)
	};
	// Every bounded byte as an escaped control character, as the planner probes.
	let mut probe = context.clone();
	let mut cumulative = 0;
	let bounds: Vec<_> = calls
		.iter()
		.take(3)
		.map(|call| {
			let event = ContextEvent::tool(
				call.clone(),
				json!({"bound": "\u{1}".repeat(64 + RESULT_ENVELOPE_BYTES)}),
			);
			cumulative += context::tool_event_growth(&probe, &event);
			probe.push(event);
			cumulative
		})
		.collect();
	let [one, two, three] = bounds[..] else {
		panic!("three reads precede the write");
	};
	assert!(one > 7 * (64 + RESULT_ENVELOPE_BYTES));
	let reserve = TOOL_EVENT_RESERVE;
	assert_eq!(planned(0, two + 2 * reserve - 1), 0);
	assert_eq!(planned(0, two + 2 * reserve), 2);
	assert_eq!(planned(0, three + reserve), 3);
	assert_eq!(planned(one, one + two + 2 * reserve), 2);
}

#[rstest]
#[case::first_call_broken(0, 0)]
#[case::middle_call_broken(1, 0)]
#[case::last_call_broken(2, 2)]
fn calls_whose_arguments_did_not_parse_end_the_batch(#[case] broken: usize, #[case] end: usize) {
	let mut calls = calls(&["read", "read", "read"]);
	calls[broken] =
		ToolCall::from_provider_text(calls[broken].id.clone(), "read".into(), "{\"path\": ");
	assert!(calls[broken].unparsed_arguments().is_some());
	let planned = plan_tool_batch(&Context::default(), &calls, 0, &tools(), None, 8, ROOMY);
	assert_eq!(planned, end);
}

#[test]
fn memory_amend_batches_distinct_paths_and_stops_before_confirmation() {
	let mut edits = calls(&["edit", "edit", "edit"]);
	for (call, path) in edits.iter_mut().zip(["a", "b", "a"]) {
		call.arguments = json!({"scope":"personal","path":path,"operation":"append_amendment"});
	}
	let plan = |calls: &[ToolCall]| {
		plan_tool_batch(&Context::default(), calls, 0, &tools(), None, 8, ROOMY)
	};
	assert_eq!(plan(&edits), 2);
	let mut mixed = calls(&["read", "edit"]);
	mixed[1].arguments = edits[0].arguments.clone();
	assert_eq!(plan(&mixed), 0);
	mixed.reverse();
	assert_eq!(plan(&mixed), 0);
	edits[1].arguments["operation"] = json!("propose_verification");
	assert_eq!(plan(&edits), 0);
	use aidash_domain::{registry::bindings::QualifiedRef, tool::ToolIdentity};
	let builtin = builtin_contract("memory_amend").unwrap();
	let mut descriptor = builtin.clone();
	descriptor.identity = ToolIdentity::Descriptor(QualifiedRef::builtin("home", "memory_amend"));
	for contract in [builtin, descriptor] {
		let contract = contract.for_call(&edits[1].arguments);
		let id = uuid::Uuid::new_v4();
		let output = json!({"human_request_id":id});
		let result = crate::execution::decode_continuation(
			&contract,
			&output,
			&edits[1].arguments,
			aidash_domain::WaitReceipt::for_call(false, "memory_amend"),
		)
		.unwrap();
		assert_eq!(
			result,
			aidash_domain::ToolContinuation::AwaitHuman { request_id: id }
		);
	}
}
