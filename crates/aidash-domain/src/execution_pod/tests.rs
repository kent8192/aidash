use super::*;
use crate::task::{AgentRef, GoalText, Leave, NewTask, RunKind, Task, TaskLimits, WaitReason};
use uuid::Uuid;

const T0: DateTime<Utc> = DateTime::UNIX_EPOCH;
const LEASE: Duration = Duration::seconds(30);
const GRACE: Duration = DEFAULT_IDLE_GRACE;
const IMAGE_A: &str =
	"ghcr.io/aidash/base@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const IMAGE_B: &str =
	"ghcr.io/aidash/base@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn at(seconds: i64) -> DateTime<Utc> {
	T0 + Duration::seconds(seconds)
}

fn new_run() -> TaskRun {
	let (task, _) = Task::start(
		NewTask {
			id: Uuid::from_u128(10).into(),
			workspace_id: Uuid::from_u128(20).into(),
			requester: Uuid::from_u128(30).into(),
			title: "Install packages".into(),
			goal: GoalText::parse("Compile and run.").unwrap(),
			limits: TaskLimits::default(),
			duty_event_id: None,
		},
		T0,
	)
	.unwrap();
	let mut run = TaskRun::ready(
		Uuid::from_u128(1).into(),
		&task,
		RunKind::Participant,
		AgentRef {
			agent_id: "coder".into(),
			agent_version: "1.0.0".into(),
		},
		T0,
	);
	run.acquire("worker-1", LEASE, T0).unwrap();
	run
}

#[test]
fn reuse_across_execution_generations_keeps_pod_generation_and_replaces_after_release_or_loss() {
	let mut run = new_run();
	let gen1 = run.authority();
	let mut pod = RunPod::start(gen1, IMAGE_A.into(), RuntimeKind::Gvisor, T0);
	assert_eq!(pod.pod_generation.get(), 1);
	assert_eq!(pod.bound_execution_generation, None);
	assert_eq!(pod.state, RunPodState::Starting);
	assert_eq!(pod.replacements, 0);

	// Same generation attach is idempotent.
	assert_eq!(
		pod.attach(&gen1, IMAGE_A, RuntimeKind::Gvisor, at(1))
			.unwrap(),
		Attach::Same
	);

	pod.attached(
		&gen1,
		pod.pod_generation,
		Some("uid-1".into()),
		Some("node-a".into()),
		false,
		at(2),
	)
	.unwrap();
	assert_eq!(pod.state, RunPodState::Running);
	assert_eq!(pod.bound_execution_generation, Some(gen1.generation));
	assert_eq!(pod.pod_uid.as_deref(), Some("uid-1"));
	assert_eq!(pod.node.as_deref(), Some("node-a"));
	assert_eq!(pod.reason, PodReason::Created);

	// Idle after checkpoint.
	pod.idle(&gen1, GRACE, at(10)).unwrap();
	assert_eq!(pod.state, RunPodState::Idle);
	assert_eq!(pod.idle_since, Some(at(10)));
	assert_eq!(pod.release_at, Some(at(310)));
	assert_eq!(pod.reason, PodReason::LeaseEnded);

	// Old generation cannot re-attach to an idle Pod.
	assert!(
		pod.attach(&gen1, IMAGE_A, RuntimeKind::Gvisor, at(11))
			.is_err()
	);

	// Next execution generation rebinds the same pod_generation.
	run.leave(&gen1, Leave::Yield, at(10)).unwrap();
	let gen2 = run.acquire("worker-2", LEASE, at(20)).unwrap();
	assert_eq!(
		pod.attach(&gen2, IMAGE_A, RuntimeKind::Gvisor, at(20))
			.unwrap(),
		Attach::Rebind
	);
	assert_eq!(pod.pod_generation.get(), 1);
	assert_eq!(pod.execution_generation, gen2.generation);
	// Confirmed Runner binding remains gen1 until attached() confirms gen2 (H3-1).
	assert_eq!(pod.bound_execution_generation, Some(gen1.generation));
	assert_eq!(pod.state, RunPodState::Starting);
	assert_eq!(pod.idle_since, None);
	assert_eq!(pod.release_at, None);
	assert_eq!(pod.replacements, 0);
	assert_eq!(pod.reason, PodReason::Reused);

	// Stale generation is refused on every mutation.
	assert!(
		pod.attached(&gen1, pod.pod_generation, None, None, true, at(21))
			.is_err()
	);
	assert!(pod.idle(&gen1, GRACE, at(21)).is_err());
	assert!(
		pod.attach(&gen1, IMAGE_A, RuntimeKind::Gvisor, at(21))
			.is_err()
	);

	pod.attached(
		&gen2,
		pod.pod_generation,
		Some("uid-1".into()),
		Some("node-a".into()),
		true,
		at(21),
	)
	.unwrap();
	assert_eq!(pod.state, RunPodState::Running);
	assert_eq!(pod.bound_execution_generation, Some(gen2.generation));
	assert_eq!(pod.reason, PodReason::Reused);

	// Runner reports pod_discarded during ensure -> replace bumps pod_generation once.
	let next_pod_gen = pod
		.replace(
			&gen2,
			pod.pod_generation,
			PodReason::TerminationUnconfirmed,
			at(22),
		)
		.unwrap();
	assert_eq!(next_pod_gen.get(), 2);
	assert_eq!(pod.bound_execution_generation, None);
	assert_eq!(pod.replacements, 1);
	assert_eq!(pod.pod_uid, None);
	assert_eq!(pod.node, None);
	assert_eq!(pod.state, RunPodState::Starting);
	assert_eq!(pod.reason, PodReason::TerminationUnconfirmed);

	// M5-1: A Starting replacement whose reason came from the previous incarnation's
	// TerminationUnconfirmed must NOT leak that old reason into its own PodLost -> Gone.
	let mut replaced = pod.clone();
	replaced
		.retired(
			&gen2,
			replaced.pod_generation,
			NonZeroU64::new(1).unwrap(),
			at(22),
		)
		.unwrap();
	replaced.release(PodReason::PodLost, at(23));
	assert_eq!(replaced.state, RunPodState::Releasing);
	assert_eq!(replaced.reason, PodReason::PodLost);
	replaced.gone(PodReason::PodLost, at(24)).unwrap();
	assert_eq!(replaced.state, RunPodState::Gone);
	assert_eq!(replaced.reason, PodReason::PodLost);

	// Direct Starting -> Gone(PodLost) also uses the new incarnation's PodLost.
	let mut direct_lost = pod.clone();
	direct_lost
		.retired(
			&gen2,
			direct_lost.pod_generation,
			NonZeroU64::new(1).unwrap(),
			at(22),
		)
		.unwrap();
	direct_lost.gone(PodReason::PodLost, at(23)).unwrap();
	assert_eq!(direct_lost.reason, PodReason::PodLost);

	// M4-1 & R4-L1: Once already Releasing(OutOfMemory), stale PodLost or
	// TerminationUnconfirmed in release(), replace(), or gone() preserves OutOfMemory.
	let mut oom_pod = pod.clone();
	oom_pod
		.retired(
			&gen2,
			oom_pod.pod_generation,
			NonZeroU64::new(1).unwrap(),
			at(22),
		)
		.unwrap();
	oom_pod.release(PodReason::OutOfMemory, at(23));
	oom_pod.release(PodReason::PodLost, at(24));
	oom_pod.release(PodReason::TerminationUnconfirmed, at(24));
	assert_eq!(oom_pod.reason, PodReason::OutOfMemory);
	let mut oom_replaced = oom_pod.clone();
	oom_replaced
		.replace(
			&gen2,
			oom_replaced.pod_generation,
			PodReason::TerminationUnconfirmed,
			at(25),
		)
		.unwrap();
	assert_eq!(oom_replaced.replaced_reason, Some(PodReason::OutOfMemory));
	oom_pod.gone(PodReason::PodLost, at(25)).unwrap();
	assert_eq!(oom_pod.reason, PodReason::OutOfMemory);

	// Releasing -> attach while release is in flight creates pod_generation 3 and retires 2.
	pod.release(PodReason::ResourcePressure, at(25));
	assert_eq!(pod.state, RunPodState::Releasing);
	assert_eq!(pod.release_at, Some(at(25)));
	assert!(pod.idle(&gen2, GRACE, at(26)).is_err());

	run.leave(&gen2, Leave::Yield, at(26)).unwrap();
	let gen3 = run.acquire("worker-3", LEASE, at(27)).unwrap();
	assert_eq!(
		pod.attach(&gen3, IMAGE_A, RuntimeKind::Gvisor, at(27))
			.unwrap(),
		Attach::Create {
			retire_through: Some(NonZeroU64::new(2).unwrap()),
		}
	);
	assert_eq!(pod.pod_generation.get(), 3);
	assert_eq!(pod.replacements, 2);

	// Gone refuses while retire_through is still pending (H3-2).
	assert!(pod.gone(PodReason::OutOfMemory, at(29)).is_err());
	assert_eq!(pod.state, RunPodState::Starting);
	pod.retired(
		&gen3,
		pod.pod_generation,
		NonZeroU64::new(2).unwrap(),
		at(29),
	)
	.unwrap();

	// Gone -> attach creates pod_generation 4 with no retire_through needed,
	// preserving the prior incarnation's OutOfMemory reason in replaced_reason across attach() and attached() (R3-L2).
	pod.gone(PodReason::OutOfMemory, at(30)).unwrap();
	assert_eq!(pod.state, RunPodState::Gone);
	assert_eq!(pod.bound_execution_generation, None);
	assert_eq!(pod.pod_uid, None);
	assert_eq!(pod.node, None);
	assert_eq!(
		pod.attach(&gen3, IMAGE_A, RuntimeKind::Gvisor, at(31))
			.unwrap(),
		Attach::Create {
			retire_through: None,
		}
	);
	assert_eq!(pod.pod_generation.get(), 4);
	assert_eq!(pod.replacements, 3);
	assert_eq!(pod.reason, PodReason::Created);
	assert_eq!(pod.replaced_reason, Some(PodReason::OutOfMemory));
	pod.attached(
		&gen3,
		pod.pod_generation,
		Some("uid-4".into()),
		Some("node-b".into()),
		false,
		at(32),
	)
	.unwrap();
	assert_eq!(pod.reason, PodReason::Created);
	assert_eq!(pod.replaced_reason, Some(PodReason::OutOfMemory));
}

#[test]
fn image_or_runtime_change_forces_new_incarnation_and_zero_grace_releases_immediately() {
	let mut run = new_run();
	let gen1 = run.authority();
	let mut pod = RunPod::start(gen1, IMAGE_A.into(), RuntimeKind::Gvisor, T0);
	pod.attached(
		&gen1,
		pod.pod_generation,
		Some("u1".into()),
		Some("n1".into()),
		false,
		at(1),
	)
	.unwrap();

	// Zero grace goes straight to Releasing with IdleExpired.
	pod.idle(&gen1, Duration::zero(), at(5)).unwrap();
	assert_eq!(pod.state, RunPodState::Releasing);
	assert_eq!(pod.idle_since, None);
	assert_eq!(pod.release_at, Some(at(5)));
	assert_eq!(pod.reason, PodReason::IdleExpired);

	// Image change on an Idle Pod forces replacement instead of rebind.
	run.leave(&gen1, Leave::Yield, at(5)).unwrap();
	let gen2 = run.acquire("worker-2", LEASE, at(6)).unwrap();
	pod.attach(&gen2, IMAGE_A, RuntimeKind::Gvisor, at(6))
		.unwrap();
	pod.attached(
		&gen2,
		pod.pod_generation,
		Some("u2".into()),
		Some("n1".into()),
		false,
		at(7),
	)
	.unwrap();
	pod.idle(&gen2, GRACE, at(10)).unwrap();

	run.leave(&gen2, Leave::Yield, at(10)).unwrap();
	let gen3 = run.acquire("worker-3", LEASE, at(15)).unwrap();
	assert_eq!(
		pod.attach(&gen3, IMAGE_B, RuntimeKind::Gvisor, at(15))
			.unwrap(),
		Attach::Create {
			retire_through: Some(NonZeroU64::new(2).unwrap()),
		}
	);
	assert_eq!(pod.image, IMAGE_B);
	assert_eq!(pod.pod_generation.get(), 3);
}

#[test]
fn is_due_covers_idle_expiry_ended_run_pause_releasing_and_crashed_worker() {
	let mut run = new_run();
	let gen1 = run.authority();
	let mut pod = RunPod::start(gen1, IMAGE_A.into(), RuntimeKind::Gvisor, T0);
	pod.attached(
		&gen1,
		pod.pod_generation,
		Some("u1".into()),
		Some("n1".into()),
		false,
		at(1),
	)
	.unwrap();

	// Active lease: not due.
	assert_eq!(pod.is_due(&run, GRACE, at(10)), None);
	// Lease expired at 30s, grace 300s -> due at 330s even if Worker crashed without calling idle().
	assert_eq!(pod.is_due(&run, GRACE, at(329)), None);
	assert_eq!(
		pod.is_due(&run, GRACE, at(330)),
		Some(PodReason::IdleExpired)
	);

	// Paused while running: not due while lease is live (Worker is checkpointing), due once lease expires.
	run.pause(at(15)).unwrap();
	assert_eq!(pod.is_due(&run, GRACE, at(29)), None);
	assert_eq!(pod.is_due(&run, GRACE, at(30)), Some(PodReason::Paused));
	run.unpause(at(20)).unwrap();

	// Idle Pod: due at release_at, or immediately if Run is paused or ended.
	pod.idle(&gen1, GRACE, at(20)).unwrap();
	run.leave(&gen1, Leave::Wait(WaitReason::HumanQuestion), at(20))
		.unwrap();
	assert_eq!(pod.is_due(&run, GRACE, at(319)), None);
	assert_eq!(
		pod.is_due(&run, GRACE, at(320)),
		Some(PodReason::IdleExpired)
	);

	run.pause(at(25)).unwrap();
	assert_eq!(pod.is_due(&run, GRACE, at(25)), Some(PodReason::Paused));
	run.unpause(at(26)).unwrap();

	// Ended Run makes even a fresh Idle or Running Pod immediately due.
	run.stop();
	assert_eq!(pod.is_due(&run, GRACE, at(26)), Some(PodReason::RunEnded));

	// Releasing preserves its specific reason even after Run ends.
	pod.release(PodReason::ImageRevoked, at(26));
	assert_eq!(
		pod.is_due(&run, GRACE, at(26)),
		Some(PodReason::ImageRevoked)
	);

	// Gone is never due.
	pod.gone(PodReason::ImageRevoked, at(27)).unwrap();
	assert_eq!(pod.is_due(&run, GRACE, at(999)), None);
}

#[test]
fn wrong_scope_is_forbidden_and_accelerator_names_are_validated() {
	let run = new_run();
	let mut pod = RunPod::start(run.authority(), IMAGE_A.into(), RuntimeKind::Gvisor, T0);
	let mut foreign = run.authority();
	foreign.run_id = Uuid::from_u128(999).into();
	assert!(
		pod.attach(&foreign, IMAGE_A, RuntimeKind::Gvisor, at(1))
			.unwrap_err()
			.is_forbidden()
	);

	let gpu = AcceleratorRequest::parse("nvidia.com/gpu", NonZeroU32::new(1).unwrap()).unwrap();
	assert_eq!(gpu.resource, "nvidia.com/gpu");
	assert!(AcceleratorRequest::parse("gpu", NonZeroU32::new(1).unwrap()).is_err());
	assert!(AcceleratorRequest::parse("UPPER.com/gpu", NonZeroU32::new(1).unwrap()).is_err());
	assert!(AcceleratorRequest::parse("nvidia.com/", NonZeroU32::new(1).unwrap()).is_err());
	assert!(AcceleratorRequest::parse("/gpu", NonZeroU32::new(1).unwrap()).is_err());
	assert!(AcceleratorRequest::parse("nvidia.com/gpu bad", NonZeroU32::new(1).unwrap()).is_err());
}

#[test]
fn enums_and_pod_needs_round_trip() {
	for kind in [RuntimeKind::Gvisor, RuntimeKind::MicroVm] {
		let s = kind.as_str();
		assert_eq!(s.parse::<RuntimeKind>().unwrap(), kind);
	}
	for state in [
		RunPodState::Starting,
		RunPodState::Running,
		RunPodState::Idle,
		RunPodState::Releasing,
		RunPodState::Gone,
	] {
		assert_eq!(state.as_str().parse::<RunPodState>().unwrap(), state);
	}
	for reason in [
		PodReason::Created,
		PodReason::Reused,
		PodReason::LeaseEnded,
		PodReason::IdleExpired,
		PodReason::ResourcePressure,
		PodReason::Paused,
		PodReason::RunEnded,
		PodReason::SaveFailed,
		PodReason::TerminationUnconfirmed,
		PodReason::PodLost,
		PodReason::OutOfMemory,
		PodReason::Evicted,
		PodReason::ImageRevoked,
		PodReason::HelperIncompatible,
	] {
		assert_eq!(reason.as_str().parse::<PodReason>().unwrap(), reason);
	}
	let needs = PodNeeds::default();
	assert_eq!(needs.runtime, RuntimeKind::Gvisor);
	assert!(needs.accelerators.is_empty());
	let decoded: PodNeeds = serde_json::from_str("{}").unwrap();
	assert_eq!(decoded, needs);
}

#[test]
fn run_pause_blocks_acquisition_until_unpaused_and_clears_on_terminal_phase() {
	let mut run = new_run();
	let gen1 = run.authority();
	// Pausing while running is idempotent and does not revoke the current holder's admits
	// so it can finish checkpointing and yield.
	assert_eq!(run.pause(at(5)), Ok(true));
	assert_eq!(run.pause(at(6)), Ok(false));
	assert_eq!(run.paused_at, Some(at(5)));
	assert!(run.admits(&gen1, at(10)).is_ok());

	// Even after the lease expires, a paused Run refuses takeover with Paused.
	let err = run.acquire("worker-2", LEASE, at(35)).unwrap_err();
	assert_eq!(err, Error::from(RunRefusal::Paused));

	// Yielding leaves the Run Ready but still paused and non-acquirable.
	run.leave(&gen1, Leave::Yield, at(10)).unwrap();
	assert_eq!(run.phase, RunPhase::Ready);
	assert_eq!(run.paused_at, Some(at(5)));
	assert_eq!(
		run.acquire("worker-2", LEASE, at(12)).unwrap_err(),
		Error::from(RunRefusal::Paused)
	);

	// Unpausing restores acquisition and refreshes last_progress_at.
	assert_eq!(run.unpause(at(50)), Ok(true));
	assert_eq!(run.unpause(at(51)), Ok(false));
	assert_eq!(run.paused_at, None);
	assert_eq!(run.last_progress_at, at(50));
	let gen2 = run.acquire("worker-2", LEASE, at(52)).unwrap();
	assert_eq!(gen2.generation.get(), 2);

	// Ending a paused Run clears paused_at and refuses further pause/unpause with Ended.
	assert_eq!(run.pause(at(55)), Ok(true));
	run.stop();
	assert_eq!(run.paused_at, None);
	assert_eq!(run.pause(at(60)), Err(RunRefusal::Ended));
	assert_eq!(run.unpause(at(60)), Err(RunRefusal::Ended));
}
