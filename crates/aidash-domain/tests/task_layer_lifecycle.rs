//! Model test of the Task Layer lifecycle (#1731).
//!
//! The reference side only decides which events may happen next: how the
//! Task progresses and how many faults are left. The system under test runs
//! the production reducer (`lifecycle::next`) against a small simulated world
//! (Kubernetes, one node at a time, a blob store and a stateless Runner) that
//! carries out the reducer's commands and reports back, in any order.
//!
//! Properties:
//! 1. an ended Task eventually returns its storage reservation;
//! 2. generations only increase, and at most one unfenced Pod runs;
//! 3. a volume is never deleted while it holds changes no saved copy has,
//!    unless a person discarded it;
//! 4. a Runner restart at any moment loses nothing: unless the volume
//!    vanished or a person discarded the Layer, the last write the server
//!    allowed is what the Layer keeps;
//! 5. every state that is not final has a way out (the drain terminates);
//! 6. a Checkpoint Tree never unsaves its checkpoint, every stored slot
//!    satisfies the database CHECKs, and no tree is left pending (ADR 0255);
//! 7. the copy that is read for a completed Task holds everything the Task had
//!    written when it completed, and there always comes one (#2710);
//! 8. a Layer gives its resting copy only while that holds everything written
//!    to it, however often its Task was resumed.
use aidash_domain::scratch::lifecycle::{
	self, CheckpointTree, Command, Event, Layer, LayerState, MaterializationErrorKind,
	MaterializationState, Observation, ObservationKind, PodEndReason, Slot,
};
use chrono::{DateTime, Duration, Utc};
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};
use std::{
	collections::{BTreeMap, VecDeque},
	num::NonZeroU64,
};
use uuid::Uuid;

const LAYER: Uuid = Uuid::from_u128(0x1a);
const FIRST_TASK: Uuid = Uuid::from_u128(0x7a);
const POD: Uuid = Uuid::from_u128(0x90);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskPhase {
	Running,
	Waiting,
	/// The server has not told the Layer yet.
	Completed,
	Ended,
}

#[derive(Clone, Debug)]
struct Plan {
	task: TaskPhase,
	hand_overs: u8,
	node_losses: u8,
	vanishes: u8,
	thread_deleted: bool,
}

#[derive(Clone, Debug)]
enum Transition {
	Place,
	Wait,
	/// The Task completes, mostly right after its last Stint wrote. Its Fold
	/// asks for a copy.
	Complete {
		writes: bool,
	},
	/// The Fold tries again.
	Fold,
	End {
		stop_after: i64,
	},
	HandOver,
	StintEnd,
	Write,
	Deliver(usize),
	Advance(i64),
	RunnerRestart,
	LosePod {
		reported: bool,
	},
	LoseNode,
	VanishVolume,
	FailSnapshot {
		counted: bool,
	},
	GrowthWanted {
		fits: bool,
	},
	RefuseGrowth,
	Sample {
		urgent: bool,
		recovered: bool,
	},
	Discard,
	SaveAgain,
	DeleteThread,
	/// A waiting child asks for the tree of the n-th checkpoint.
	RequestTree(usize),
	/// The next derivation fails or pauses this way.
	FailTree(MaterializationErrorKind),
}

struct Plans;

fn complete() -> BoxedStrategy<Transition> {
	prop::bool::weighted(0.8)
		.prop_map(|writes| Transition::Complete { writes })
		.boxed()
}

impl ReferenceStateMachine for Plans {
	type State = Plan;
	type Transition = Transition;

	fn init_state() -> BoxedStrategy<Plan> {
		Just(Plan {
			task: TaskPhase::Running,
			hand_overs: 1,
			node_losses: 1,
			vanishes: 1,
			thread_deleted: false,
		})
		.boxed()
	}

	fn transitions(plan: &Plan) -> BoxedStrategy<Transition> {
		let mut choices: Vec<(u32, BoxedStrategy<Transition>)> = vec![
			(12, (0usize..8).prop_map(Transition::Deliver).boxed()),
			(5, (1i64..120).prop_map(Transition::Advance).boxed()),
			(2, Just(Transition::RunnerRestart).boxed()),
			(
				2,
				any::<bool>()
					.prop_map(|reported| Transition::LosePod { reported })
					.boxed(),
			),
			(
				2,
				any::<bool>()
					.prop_map(|counted| Transition::FailSnapshot { counted })
					.boxed(),
			),
			(3, Just(Transition::Write).boxed()),
			(
				1,
				any::<bool>()
					.prop_map(|fits| Transition::GrowthWanted { fits })
					.boxed(),
			),
			(1, Just(Transition::RefuseGrowth).boxed()),
			(
				1,
				(any::<bool>(), any::<bool>())
					.prop_map(|(urgent, recovered)| Transition::Sample { urgent, recovered })
					.boxed(),
			),
			(1, Just(Transition::Discard).boxed()),
			(1, Just(Transition::SaveAgain).boxed()),
			(3, (0usize..4).prop_map(Transition::RequestTree).boxed()),
			(
				1,
				prop::sample::select(MaterializationErrorKind::ALL)
					.prop_map(Transition::FailTree)
					.boxed(),
			),
		];
		if !plan.thread_deleted {
			match plan.task {
				TaskPhase::Running => {
					choices.push((3, Just(Transition::Place).boxed()));
					choices.push((2, Just(Transition::Wait).boxed()));
					choices.push((2, Just(Transition::StintEnd).boxed()));
					choices.push((2, complete()));
					choices.push((
						2,
						(0i64..90)
							.prop_map(|stop_after| Transition::End { stop_after })
							.boxed(),
					));
				}
				TaskPhase::Completed => {
					choices.push((2, Just(Transition::StintEnd).boxed()));
					choices.push((2, Just(Transition::Fold).boxed()));
					choices.push((
						2,
						(0i64..90)
							.prop_map(|stop_after| Transition::End { stop_after })
							.boxed(),
					));
				}
				TaskPhase::Waiting => {
					choices.push((3, Just(Transition::Place).boxed()));
					choices.push((1, complete()));
					choices.push((
						1,
						(0i64..90)
							.prop_map(|stop_after| Transition::End { stop_after })
							.boxed(),
					));
				}
				TaskPhase::Ended => choices.push((1, Just(Transition::Fold).boxed())),
			}
			if plan.hand_overs > 0 {
				choices.push((1, Just(Transition::HandOver).boxed()));
			}
			choices.push((1, Just(Transition::DeleteThread).boxed()));
		}
		if plan.node_losses > 0 {
			choices.push((1, Just(Transition::LoseNode).boxed()));
		}
		if plan.vanishes > 0 {
			choices.push((1, Just(Transition::VanishVolume).boxed()));
		}
		prop::strategy::Union::new_weighted(choices).boxed()
	}

	fn preconditions(plan: &Plan, transition: &Transition) -> bool {
		match transition {
			Transition::Place | Transition::Complete { .. } => {
				!plan.thread_deleted && matches!(plan.task, TaskPhase::Running | TaskPhase::Waiting)
			}
			Transition::Wait => !plan.thread_deleted && plan.task == TaskPhase::Running,
			Transition::StintEnd => {
				!plan.thread_deleted
					&& matches!(plan.task, TaskPhase::Running | TaskPhase::Completed)
			}
			Transition::End { .. } => !plan.thread_deleted && plan.task != TaskPhase::Ended,
			Transition::HandOver => !plan.thread_deleted && plan.hand_overs > 0,
			Transition::DeleteThread => !plan.thread_deleted,
			Transition::LoseNode => plan.node_losses > 0,
			Transition::VanishVolume => plan.vanishes > 0,
			_ => true,
		}
	}

	fn apply(mut plan: Plan, transition: &Transition) -> Plan {
		match transition {
			Transition::Place => plan.task = TaskPhase::Running,
			Transition::Wait => plan.task = TaskPhase::Waiting,
			Transition::Complete { .. } => plan.task = TaskPhase::Completed,
			Transition::End { .. } => plan.task = TaskPhase::Ended,
			Transition::HandOver => {
				plan.hand_overs -= 1;
				plan.task = TaskPhase::Running;
			}
			Transition::DeleteThread => {
				plan.thread_deleted = true;
				plan.task = TaskPhase::Ended;
			}
			Transition::LoseNode => plan.node_losses -= 1,
			Transition::VanishVolume => plan.vanishes -= 1,
			_ => {}
		}
		plan
	}
}

/// A Kubernetes Pod in the simulated world.
#[derive(Clone, Debug)]
struct WorldPod {
	generation: NonZeroU64,
	uid: String,
	node: u32,
	/// The volume it mounted.
	claim: String,
	alive: bool,
}

/// What reaches the server later. `Observe` comes from the Runner's watch
/// and dies with a restarted Runner; `Server` is the answer to a server call,
/// which the server's outbox repeats until it gets one.
#[derive(Clone, Debug)]
enum Reaction {
	/// Kubernetes ends a Pod some time after it was asked to; a restarted
	/// Runner does not undo that.
	Kill {
		generation: NonZeroU64,
		reason: PodEndReason,
	},
	Observe(Observation),
	Server(Event),
}

/// The simulated world plus the server state, run with the production reducer.
#[derive(Clone, Debug)]
struct Harness {
	slot: Slot,
	now: DateTime<Utc>,
	pods: Vec<WorldPod>,
	/// The volume's claim and content version.
	volume: Option<(String, u32)>,
	/// Digest -> content version.
	blob: BTreeMap<String, u32>,
	queue: VecDeque<Reaction>,
	node: u32,
	serial: u32,
	content: u32,
	reservation: i64,
	fail_next: Option<bool>,
	want_place: bool,
	tasks: u128,
	max_pod_generation: u64,
	max_task_generation: u64,
	/// The Task each Pod generation served; a fence serves one Task.
	served: BTreeMap<NonZeroU64, Uuid>,
	/// The content of the last write a Stint made; 0 is the Space Base.
	written: u32,
	/// The copy the Fold of the completed Task asked for, and what the Task
	/// had written then.
	completed: Option<(Uuid, u32)>,
	/// The volume vanished, so property 4 does not apply.
	lossy: bool,
	/// How the next derivation ends; `None` publishes a tree.
	tree_fault: Option<MaterializationErrorKind>,
	/// Row ids the seam gave final copies.
	rows: u128,
}

impl Harness {
	fn new() -> Self {
		Self {
			slot: Slot::new(Layer::new(LAYER, FIRST_TASK)),
			now: DateTime::UNIX_EPOCH,
			pods: Vec::new(),
			volume: None,
			blob: BTreeMap::new(),
			queue: VecDeque::new(),
			node: 0,
			serial: 0,
			content: 0,
			reservation: 1,
			fail_next: None,
			want_place: false,
			tasks: FIRST_TASK.as_u128(),
			max_pod_generation: 0,
			max_task_generation: 0,
			served: BTreeMap::new(),
			written: 0,
			completed: None,
			lossy: false,
			tree_fault: None,
			rows: 0,
		}
	}

	fn observation(&self, generation: Option<NonZeroU64>, kind: ObservationKind) -> Reaction {
		Reaction::Observe(Observation {
			pod_id: Some(POD),
			task_layer_id: Some(LAYER),
			pod_generation: generation,
			task_generation: Some(self.slot.layer.task_generation),
			observed_at: self.now,
			kind,
		})
	}

	/// The answer to a command the server's outbox carries out.
	fn answer(&self, kind: ObservationKind) -> Reaction {
		match self.observation(None, kind) {
			Reaction::Observe(observation) => Reaction::Server(Event::Observed(observation)),
			server => server,
		}
	}

	/// Apply one server event. A refused placement is retried later, as the
	/// server's placement loop does; other refusals are dropped.
	fn server(&mut self, event: Event) {
		let had_volume = self.slot.layer.has_volume;
		let materializing = matches!(
			event,
			Event::MaterializationRequested { .. }
				| Event::MaterializationRequeued { .. }
				| Event::Materialized { .. }
				| Event::MaterializationBlocked { .. }
				| Event::MaterializationFailed { .. }
		);
		let copies = |slot: &Slot| {
			slot.checkpoints
				.iter()
				.map(|c| (c.key, c.state, c.digest.clone()))
				.collect::<Vec<_>>()
		};
		let before = copies(&self.slot);
		match lifecycle::next(&self.slot, &event, self.now) {
			Ok(step) => {
				self.slot = step.slot;
				// Property 6: a tree never changes the checkpoint it derives.
				if materializing {
					assert_eq!(copies(&self.slot), before, "{event:?}");
				}
				// The seam names a new final copy with its row id.
				for checkpoint in &mut self.slot.checkpoints {
					if checkpoint.id.is_none() {
						self.rows += 1;
						checkpoint.id = Some(Uuid::from_u128(0xf000 + self.rows));
					}
				}
				if !had_volume && self.slot.layer.has_volume {
					self.reservation += 1;
				}
				for command in step.commands {
					self.execute(command);
				}
			}
			Err(_) if matches!(event, Event::Place { .. }) => self.want_place = true,
			Err(_) => {}
		}
		if self.want_place && !matches!(event, Event::Place { .. }) {
			let ready = !self.slot.layer.task_ended
				&& matches!(
					self.slot.layer.state,
					LayerState::Active | LayerState::Stowed
				);
			if ready {
				self.want_place = false;
				self.server(Event::Place { pod_id: POD });
			}
		}
		self.check();
	}

	fn execute(&mut self, command: Command) {
		match command {
			Command::EnsurePod {
				claim_uid: Some(claim),
				..
			} if self.volume.as_ref().is_none_or(|(have, _)| *have != claim) => {
				// The Runner refuses rather than mount a blank volume.
				let reaction = self.answer(ObservationKind::VolumeGone {
					claim_uid: Some(claim),
				});
				self.queue.push_back(reaction);
			}
			Command::EnsurePod {
				pod_generation,
				restore,
				..
			} => {
				self.serial += 1;
				let uid = format!("u{}", self.serial);
				let serial = self.serial;
				let blob = &self.blob;
				let (claim, _) = self.volume.get_or_insert_with(|| {
					let content = restore.as_ref().map_or(0, |digest| blob[digest]);
					(format!("c{serial}"), content)
				});
				let claim = claim.clone();
				self.pods.push(WorldPod {
					generation: pod_generation,
					uid: uid.clone(),
					node: self.node,
					claim: claim.clone(),
					alive: true,
				});
				let reaction = self.observation(
					Some(pod_generation),
					ObservationKind::PodStarted {
						uid,
						node: format!("n{}", self.node),
						ready: true,
						claim_uid: claim,
					},
				);
				self.queue.push_back(reaction);
			}
			Command::StopPod { pod_generation }
			| Command::IdleStop { pod_generation }
			| Command::DeletePod { pod_generation } => {
				let reason = if matches!(command, Command::DeletePod { .. }) {
					PodEndReason::Lost
				} else {
					PodEndReason::Stopped
				};
				let alive = self
					.pods
					.iter()
					.any(|pod| pod.generation == pod_generation && pod.alive);
				let reaction = if alive {
					Reaction::Kill {
						generation: pod_generation,
						reason,
					}
				} else {
					// Nothing runs under that generation: the call itself
					// answers that it is gone.
					Reaction::Server(Event::Observed(Observation {
						pod_id: Some(POD),
						task_layer_id: Some(LAYER),
						pod_generation: Some(pod_generation),
						task_generation: Some(self.slot.layer.task_generation),
						observed_at: self.now,
						kind: ObservationKind::PodGone {
							uid: String::new(),
							reason,
						},
					}))
				};
				self.queue.push_back(reaction);
			}
			Command::TakeSnapshot {
				checkpoint,
				task_generation,
			} => match (!self.volume_orphaned(), &self.volume, self.fail_next.take()) {
				(false, _, _) | (_, None, _) => {
					// Under ADR 0278, checkpoints stream only from a live Pod.
					// If the Pod is gone, its Pod-owned ephemeral volume is gone too.
					if let Some((_, content)) = self.volume.take() {
						assert!(
							content == 0
								|| self.lossy || self.slot.layer.discarded
								|| self.blob.values().any(|v| *v == content),
							"ephemeral volume lost at content {content} with copies {:?}",
							self.blob
						);
					}
					let claim_uid = self.slot.layer.claim_uid.clone();
					let reaction = self.answer(ObservationKind::VolumeGone { claim_uid });
					self.queue.push_back(reaction);
				}
				(true, Some(_), Some(counted)) => {
					self.queue.push_back(Reaction::Server(Event::SaveFailed {
						task_generation,
						checkpoint,
						counted,
					}))
				}
				(true, Some((_, content)), None) => {
					let digest = format!("v{content}");
					self.blob.insert(digest.clone(), *content);
					let reaction = self.answer(ObservationKind::SnapshotUploaded {
						checkpoint,
						digest,
						bytes: 1,
					});
					self.queue.push_back(reaction);
				}
			},
			Command::VerifyCopy { checkpoint, digest } => {
				let present = self.blob.contains_key(&digest);
				self.queue.push_back(Reaction::Server(Event::CopyChecked {
					checkpoint,
					present,
				}));
			}
			Command::DeleteVolume { claim_uid } => {
				// Deleting by Layer label is idempotent: a volume that is not
				// there is gone. The answer names the claim the server asked about.
				if let Some((_, content)) = self.volume.take() {
					// Property 3. Content 0 is the Space Base: nothing to lose.
					assert!(
						content == 0
							|| self.lossy || self.slot.layer.discarded
							|| self.blob.values().any(|v| *v == content),
						"deleted a volume at content {content} with copies {:?}",
						self.blob
					);
				}
				let reaction = self.answer(ObservationKind::VolumeGone { claim_uid });
				self.queue.push_back(reaction);
			}
			Command::ExpandVolume { target } => {
				let reaction = self.answer(ObservationKind::VolumeResized { bytes: target });
				self.queue.push_back(reaction);
			}
			Command::ReturnReservation => self.reservation -= 1,
			Command::MaterializeCheckpoint { checkpoint_id } => {
				// The dedicated Materializer answers through the seam.
				let event = match self.tree_fault.take() {
					None => Event::Materialized {
						checkpoint: checkpoint_id,
						tree: CheckpointTree {
							upper_manifest: checkpoint_id,
							effective_work: checkpoint_id,
							inherited_layout: checkpoint_id,
							retained_bytes: 1,
							restore_bytes: 1,
						},
					},
					Some(MaterializationErrorKind::Quota) => Event::MaterializationBlocked {
						checkpoint: checkpoint_id,
						detail: "quota".into(),
					},
					Some(kind) => Event::MaterializationFailed {
						checkpoint: checkpoint_id,
						kind,
						detail: "fault".into(),
					},
				};
				self.queue.push_back(Reaction::Server(event));
			}
			Command::ForgetPod
			| Command::WithdrawGrowth
			| Command::NoticeFreshStart
			| Command::Warn { .. }
			| Command::ForgetLayer => {}
		}
	}

	/// Whether no Pod that owns the volume runs any more. Another Pod of the
	/// slot, such as a handed-over predecessor, does not keep it (ADR 0278).
	fn volume_orphaned(&self) -> bool {
		self.volume
			.as_ref()
			.is_some_and(|(claim, _)| !self.pods.iter().any(|pod| pod.alive && pod.claim == *claim))
	}

	/// What a freshly started Runner reports from its full listing.
	fn listing(&mut self) {
		let mut reactions = Vec::new();
		for pod in &self.pods {
			let kind = if pod.alive {
				ObservationKind::PodStarted {
					uid: pod.uid.clone(),
					node: format!("n{}", pod.node),
					ready: true,
					claim_uid: pod.claim.clone(),
				}
			} else {
				ObservationKind::PodGone {
					uid: pod.uid.clone(),
					reason: PodEndReason::Lost,
				}
			};
			reactions.push(self.observation(Some(pod.generation), kind));
		}
		// The server diffs the listed claims against the one it knows; a
		// claim it never saw cannot be missing yet.
		let listed = self.volume.as_ref().map(|(claim, _)| claim.as_str());
		if let Some(known) = self.slot.layer.claim_uid.clone()
			&& listed != Some(known.as_str())
		{
			reactions.push(self.observation(
				None,
				ObservationKind::VolumeGone {
					claim_uid: Some(known),
				},
			));
		}
		self.queue.extend(reactions);
	}

	fn deliver(&mut self, index: usize) {
		if self.queue.is_empty() {
			return;
		}
		let index = index % self.queue.len();
		let reaction = self.queue.remove(index).expect("in range");
		match reaction {
			Reaction::Kill { generation, reason } => {
				let alive = self
					.pods
					.iter_mut()
					.find(|pod| pod.generation == generation && pod.alive);
				if let Some(pod) = alive {
					pod.alive = false;
					let uid = pod.uid.clone();
					// Deleting the Pod garbage-collects its Pod-owned ephemeral
					// volume (ADR 0278).
					if self.volume_orphaned()
						&& let Some((_, content)) = self.volume.take()
					{
						assert!(
							content == 0
								|| self.lossy || self.slot.layer.discarded
								|| self.blob.values().any(|v| *v == content),
							"Pod stop deleted ephemeral volume at content {content} with copies {:?}",
							self.blob
						);
					}
					let reaction = self
						.observation(Some(generation), ObservationKind::PodGone { uid, reason });
					self.queue.push_back(reaction);
				}
			}
			Reaction::Observe(observation) => self.server(Event::Observed(observation)),
			Reaction::Server(event) => self.server(event),
		}
	}

	fn advance(&mut self, seconds: i64) {
		let had_live_pod = self
			.slot
			.pod
			.as_ref()
			.is_some_and(|pod| pod.state.live() && pod.lease_expires_at.is_some());
		self.now += Duration::seconds(seconds);
		self.server(Event::Tick);
		// A lease lapse simulates an unpreventable Pod loss under ADR 0278.
		if had_live_pod
			&& self
				.slot
				.pod
				.as_ref()
				.is_some_and(|pod| pod.state == lifecycle::PodState::Lost)
			&& self.volume.is_some()
			&& self.slot.layer.state != LayerState::Releasing
		{
			self.lossy = true;
		}
	}

	/// Properties 2 and the reservation balance, after every step.
	fn check(&mut self) {
		if let Some(pod) = &self.slot.pod {
			let generation = pod.generation.get();
			assert!(
				generation >= self.max_pod_generation,
				"Pod generation went back"
			);
			self.max_pod_generation = generation;
			let unfenced = self
				.pods
				.iter()
				.filter(|p| p.alive && p.generation == pod.generation)
				.count();
			assert!(unfenced <= 1, "{unfenced} unfenced Pods run");
			if pod.state.live()
				&& let Some(task) = pod.task_id
			{
				let first = *self.served.entry(pod.generation).or_insert(task);
				assert_eq!(
					first, task,
					"generation {} served two Tasks",
					pod.generation
				);
			}
		}
		// A quiet slot may copy and delete its volume: no sandbox may write.
		if self.slot.pod.as_ref().is_none_or(lifecycle::Pod::quiet) {
			let running: Vec<_> = self.pods.iter().filter(|pod| pod.alive).collect();
			assert!(running.is_empty(), "quiet while {running:?} run");
		}
		for checkpoint in &self.slot.checkpoints {
			assert!(checkpoint.consistent(), "property 6: {checkpoint:?}");
		}
		if let Some((asked, written)) = self.completed
			&& !self.lossy
			&& !self.slot.layer.discarded
			&& let Some(copy) = self.slot.copy_since(asked)
		{
			let content = self.blob[copy.digest.as_ref().expect("saved")];
			assert!(
				content >= written,
				"property 7: read {content} for {written} from {:#?}",
				self.slot.checkpoints
			);
		}
		// A look at a Layer without a mounted volume waits for no copy.
		let resting = match self.slot.resting_copy() {
			Some(copy) => Some(self.blob[copy.digest.as_ref().expect("saved")]),
			None => (!self.slot.layer.mounted()).then_some(0),
		};
		if let Some(content) = resting
			&& !self.lossy
			&& !self.slot.layer.discarded
		{
			assert!(
				content >= self.written,
				"property 8: rests on {content} after {} in {:#?}",
				self.written,
				self.slot
			);
		}
		let generation = self.slot.layer.task_generation.get();
		assert!(
			generation >= self.max_task_generation,
			"Task generation went back"
		);
		self.max_task_generation = generation;
		assert_eq!(
			self.reservation,
			i64::from(self.slot.layer.has_volume),
			"the reservation must follow the volume"
		);
	}

	/// Only a Stint writes, and Stints run in a Pod the server saw start.
	fn write(&mut self) {
		let writer = self.slot.pod.as_ref().is_some_and(|known| {
			known.state == lifecycle::PodState::Running
				&& self
					.pods
					.iter()
					.any(|pod| pod.alive && pod.generation == known.generation)
		});
		if writer && let Some((_, content)) = &mut self.volume {
			self.content += 1;
			*content = 1000 + self.content;
			self.written = *content;
		}
	}

	/// The Fold of the completed Task reads its copy or asks for it.
	fn fold(&mut self) {
		if let Some((asked, _)) = self.completed
			&& self.slot.copy_since(asked).is_none()
		{
			self.server(Event::FreshCopyNeeded { id: asked });
		}
	}

	fn step(&mut self, transition: &Transition) {
		match transition {
			Transition::Place => self.server(Event::Place { pod_id: POD }),
			Transition::Wait => self.server(Event::Wait),
			Transition::Complete { writes } => {
				if *writes {
					self.write();
				}
				self.serial += 1;
				let asked = Uuid::from_u128(0xc000 + u128::from(self.serial));
				self.completed = Some((asked, self.written));
				self.fold();
			}
			Transition::Fold => self.fold(),
			Transition::End { stop_after } => self.server(Event::TaskEnded {
				stop_at: self.now + Duration::seconds(*stop_after),
			}),
			Transition::HandOver => {
				self.completed = None;
				// The successor resumes from the newest copy the server recorded
				// (ADR 0278). An upload whose report has not arrived is not one.
				let recorded = self
					.slot
					.newest_saved()
					.and_then(|copy| copy.digest.as_ref())
					.map_or(0, |digest| self.blob[digest]);
				if let Some((_, content)) = self.volume.take()
					&& content != recorded
				{
					self.lossy = true;
				}
				self.tasks += 1;
				self.server(Event::HandedOver {
					task_id: Uuid::from_u128(self.tasks),
				});
			}
			Transition::StintEnd => {
				self.serial += 1;
				self.server(Event::StintEnded {
					stint_id: Uuid::from_u128(u128::from(self.serial)),
				});
			}
			Transition::Write => self.write(),
			Transition::Deliver(index) => self.deliver(*index),
			Transition::Advance(seconds) => self.advance(*seconds),
			Transition::RunnerRestart => {
				// Watch reports in flight are lost; the new Runner lists the
				// world. Answers to server calls are repeated by the outbox.
				self.queue.retain(|r| !matches!(r, Reaction::Observe(_)));
				self.listing();
			}
			Transition::LosePod { reported } => {
				if let Some(pod) = self.pods.iter_mut().rev().find(|pod| pod.alive) {
					pod.alive = false;
					let (generation, uid) = (pod.generation, pod.uid.clone());
					if self.volume_orphaned()
						&& self.volume.take().is_some()
						&& self.slot.layer.state != LayerState::Releasing
					{
						self.lossy = true;
					}
					if *reported {
						let reaction = self.observation(
							Some(generation),
							ObservationKind::PodGone {
								uid,
								reason: PodEndReason::Oom,
							},
						);
						self.queue.push_back(reaction);
					}
				}
			}
			Transition::LoseNode => {
				let node = self.node;
				let mut killed = false;
				for pod in &mut self.pods {
					if pod.node == node {
						killed |= pod.alive;
						pod.alive = false;
					}
				}
				if killed
					&& self.volume_orphaned()
					&& self.volume.take().is_some()
					&& self.slot.layer.state != LayerState::Releasing
				{
					self.lossy = true;
				}
				self.node += 1;
				let reaction = self.observation(
					None,
					ObservationKind::NodeGone {
						node: format!("n{node}"),
						uid: None,
						boot_id: None,
					},
				);
				self.queue.push_back(reaction);
			}
			Transition::VanishVolume => {
				if let Some((claim, _)) = self.volume.take() {
					self.lossy = true;
					let reaction = self.observation(
						None,
						ObservationKind::VolumeGone {
							claim_uid: Some(claim),
						},
					);
					self.queue.push_back(reaction);
				}
			}
			Transition::FailSnapshot { counted } => self.fail_next = Some(*counted),
			Transition::GrowthWanted { fits } => self.server(Event::GrowthWanted {
				target: 2,
				fits: *fits,
			}),
			Transition::RefuseGrowth => self.server(Event::GrowthRefused),
			Transition::Sample { urgent, recovered } => self.server(Event::Sample {
				urgent: *urgent,
				recovered: *recovered,
			}),
			Transition::Discard => self.server(Event::Discard),
			Transition::SaveAgain => self.server(Event::SaveAgain),
			Transition::DeleteThread => self.server(Event::ThreadDeleted),
			Transition::RequestTree(index) => {
				if let Some(id) = self
					.slot
					.checkpoints
					.get(*index % self.slot.checkpoints.len().max(1))
					.and_then(|c| c.id)
				{
					self.server(Event::MaterializationRequested { checkpoint: id });
				}
			}
			Transition::FailTree(kind) => self.tree_fault = Some(*kind),
		}
	}

	/// Faults stop, the Task ends, a person retries an Unsaved Layer, and the
	/// world answers everything. Properties 1 and 5: this settles.
	fn drain(&mut self) {
		self.fail_next = None;
		self.tree_fault = None;
		self.want_place = false;
		if !self.slot.layer.task_ended {
			self.server(Event::TaskEnded { stop_at: self.now });
		}
		for round in 0..2_000 {
			if self.slot.layer.state == LayerState::Unsaved {
				self.server(Event::SaveAgain);
			}
			if self.queue.is_empty() {
				if self.settled() {
					return;
				}
				// Renew live Pod leases via Runner listing before advancing the clock
				// so a healthy live Pod held in Draining does not spuriously expire.
				if self.pods.iter().any(|pod| pod.alive) || round % 5 == 4 {
					self.listing();
					while !self.queue.is_empty() {
						self.deliver(0);
					}
				}
				self.advance(15);
			} else {
				self.deliver(0);
			}
		}
		panic!("did not settle: {:#?}", self.slot);
	}

	fn settled(&self) -> bool {
		self.slot.layer.state == LayerState::Released
			&& self.volume.is_none()
			&& !self.pods.iter().any(|pod| pod.alive)
			&& self.slot.pod.as_ref().is_none_or(lifecycle::Pod::quiet)
			// Property 6: every requested tree settles.
			&& self
				.slot
				.checkpoints
				.iter()
				.all(|c| c.materialization.state != MaterializationState::Pending)
	}
}

impl StateMachineTest for Harness {
	type SystemUnderTest = Self;
	type Reference = Plans;

	fn init_test(_: &Plan) -> Self {
		Self::new()
	}

	fn apply(mut harness: Self, _: &Plan, transition: Transition) -> Self {
		harness.step(&transition);
		harness
	}

	fn teardown(mut harness: Self, _: Plan) {
		harness.drain();
		assert_eq!(harness.reservation, 0, "property 1");
		let layer = &harness.slot.layer;
		if harness.lossy || layer.discarded {
			return;
		}
		let kept = harness
			.slot
			.newest_saved()
			.and_then(|copy| copy.digest.as_ref())
			.map_or(0, |digest| harness.blob[digest]);
		assert_eq!(
			(layer.outcome, kept),
			(
				Some(
					if harness.written == 0 && kept == 0 && harness.slot.newest_saved().is_none() {
						lifecycle::Outcome::Empty
					} else {
						lifecycle::Outcome::Saved
					}
				),
				harness.written
			),
			"property 4"
		);
		if let Some((asked, written)) = harness.completed {
			assert!(
				written == 0 || harness.slot.copy_since(asked).is_some(),
				"property 7"
			);
		}
	}
}

fn cases() -> u32 {
	std::env::var("PROPTEST_CASES")
		.ok()
		.and_then(|value| value.parse().ok())
		.unwrap_or(2_000)
}

prop_state_machine! {
	#![proptest_config(Config {
		cases: cases(),
		max_shrink_iters: 4_096,
		..Config::default()
	})]

	#[test]
	fn task_layer_lifecycle(sequential 1..60 => Harness);
}
