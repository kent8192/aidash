use aidash_application::scratch::space_base::{LayerPatch, TaskPlacement};
use aidash_domain::scratch::execution_pod::{ExecutionFence, PodCapacity};
use rstest::rstest;
use std::process::Command;
use uuid::Uuid;

#[rstest]
fn runner_accepts_task_placement(
	#[values(false, true)] patch: bool,
	#[values(false, true)] inherited: bool,
) {
	let layer_patch = || LayerPatch {
		id: Uuid::new_v4(),
		digest: "a".repeat(64),
		manifest_bytes: 2,
	};
	let placement = TaskPlacement {
		fence: ExecutionFence {
			pod_id: Uuid::new_v4(),
			pod_generation: 2_u64.try_into().unwrap(),
			task_id: Uuid::new_v4(),
			task_generation: 3_u64.try_into().unwrap(),
		},
		scratch_space_id: Uuid::new_v4(),
		layer_id: Uuid::new_v4(),
		capacity: PodCapacity::default(),
		reservation: None,
		base_manifest: "b".repeat(64),
		manifest_bytes: 2,
		patch: patch.then(layer_patch),
		inherited: inherited.then(layer_patch),
	};
	let output = Command::new("python3")
		.current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../runner"))
		.args([
			"-ESB",
			"-c",
			r"
import json, sys
from task_pods import placement
print(json.dumps(placement(json.loads(sys.argv[1]), sys.argv[2])))
",
		])
		.arg(serde_json::to_string(&placement).unwrap())
		.arg(placement.fence.task_id.to_string())
		.output()
		.expect("run the Python Task Pod placement parser");
	assert!(
		output.status.success(),
		"{}",
		String::from_utf8_lossy(&output.stderr)
	);
	let parsed: TaskPlacement = serde_json::from_slice(&output.stdout).unwrap();
	assert_eq!(parsed, placement);
}
