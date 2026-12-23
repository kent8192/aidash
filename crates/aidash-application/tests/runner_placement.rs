use aidash_application::scratch::space_base::{LayerPatch, TaskPlacement};
use aidash_domain::scratch::execution_pod::{ExecutionFence, PodCapacity};
use aidash_runner_protocol::task::Placement;
use rstest::rstest;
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
	let wire = serde_json::to_value(&placement).unwrap();
	let parsed: Placement = serde_json::from_value(wire).unwrap();
	assert_eq!(parsed.fence.task_id, placement.fence.task_id);
	let round_trip: TaskPlacement =
		serde_json::from_value(serde_json::to_value(parsed).unwrap()).unwrap();
	assert_eq!(round_trip, placement);
}
