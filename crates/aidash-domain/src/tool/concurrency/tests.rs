use super::*;
use crate::tool::builtin_contract;
use rstest::rstest;
use serde_json::json;

const CEILINGS: ReadCeilings = ReadCeilings {
	read_bytes: 16384,
	search_bytes: 32768,
};

#[test]
fn subnode_file_reads_are_not_batched_with_the_creators_working_area() {
	let input = json!({
		"file_id": uuid::Uuid::new_v4(),
		"representation": "text",
		"thread_id": uuid::Uuid::new_v4(),
		"area_id": uuid::Uuid::new_v4()
	});
	assert!(core_call("file_read", &input, CEILINGS).is_none());
}

#[test]
fn only_provider_verified_reads_declare_shared_read() {
	let mut shared = Vec::new();
	let mut memory_edits = Vec::new();
	for name in [
		"task_create",
		"task_assign",
		"task_delegate",
		"deliverable_note",
		"workspace_message",
		"memory_list",
		"memory_grep",
		"memory_read",
		"memory_amend",
		"human_request",
		"agent_discover",
		"workspace_read",
		"workspace_observe",
		"workspace_wait",
		"file_read",
		"file_search",
		"shell",
		"shell_poll",
		"shell_cancel",
		"code_interpreter",
		"python_poll",
		"python_cancel",
		"apply_patch",
		"file_share",
		"outbound_get",
	] {
		let behavior = builtin_contract(name).unwrap().behavior;
		match behavior.concurrency {
			Concurrency::SharedRead => {
				assert!(
					batchable(&behavior),
					"{name} declares shared reads without a batchable behavior"
				);
				shared.push(name);
			}
			Concurrency::MemoryEdit => {
				assert!(
					batchable(&behavior) && matches!(behavior.effect, ToolEffect::Idempotent(_)),
					"{name} declares memory edit without an idempotent batchable behavior"
				);
				memory_edits.push(name);
			}
			Concurrency::Sequential => {
				assert!(
					!batchable(&behavior),
					"{name} is sequential but marked batchable"
				);
			}
		}
	}
	assert_eq!(
		shared,
		[
			"memory_list",
			"memory_grep",
			"memory_read",
			"file_read",
			"file_search"
		]
	);
	assert_eq!(memory_edits, ["memory_amend"]);
}

#[test]
fn sequential_contracts_keep_their_pinned_serialization() {
	let mut behavior = builtin_contract("workspace_read").unwrap().behavior;
	assert!(
		serde_json::to_value(&behavior)
			.unwrap()
			.get("concurrency")
			.is_none()
	);
	behavior.concurrency = Concurrency::SharedRead;
	assert_eq!(
		serde_json::to_value(&behavior).unwrap()["concurrency"],
		"shared_read"
	);
}

#[rstest]
#[case(json!({"file_id":"00000000-0000-0000-0000-000000000001","representation":"text"}), Some(16384))]
#[case(json!({"file_id":"00000000-0000-0000-0000-000000000001","representation":"text","max_bytes":64}), Some(64))]
#[case(json!({"file_id":"00000000-0000-0000-0000-000000000001","representation":"text","max_bytes":1_000_000}), Some(16384))]
#[case(json!({"file_id":"00000000-0000-0000-0000-000000000001","representation":"metadata"}), Some(0))]
#[case(json!({"file_id":"00000000-0000-0000-0000-000000000001","representation":"model_input","expected_digest":"d"}), None)]
#[case(json!({"file_id":"not-a-uuid","representation":"text"}), None)]
fn file_reads_are_bounded_by_the_node_ceiling_and_media_stays_sequential(
	#[case] input: Value,
	#[case] bound: Option<usize>,
) {
	let call = core_call("file_read", &input, CEILINGS);
	assert_eq!(call.as_ref().map(|call| call.output_bytes), bound);
	if let Some(call) = call {
		assert_eq!(call.claims, [ResourceClaim::shared(Resource::WorkingArea)]);
	}
}
