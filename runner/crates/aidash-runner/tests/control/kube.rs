use aidash_runner::kube_transport::*;
use anyhow::Result;
use axum::body::Bytes;
use base64::{Engine, engine::general_purpose::STANDARD};
use k8s_openapi::{
	DeepMerge,
	api::{
		core::v1::{PersistentVolume, PersistentVolumeClaim, Pod},
		networking::v1::NetworkPolicy,
	},
	apimachinery::pkg::apis::meta::v1::{ObjectMeta, Status},
};
use kube::ResourceExt;
use serde_json::{Value, json};
use std::{
	collections::{HashMap, HashSet},
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	time::Duration,
};
use tokio::sync::{Notify, mpsc};

/// Holds one exec until the test releases it.
#[derive(Default)]
pub struct Hold {
	entered: Notify,
	released: Notify,
}
impl Hold {
	async fn pass(&self) {
		self.entered.notify_one();
		self.released.notified().await;
	}
	/// Wait until the exec is held. Kubernetes lists its Pod before that.
	pub async fn entered(&self) {
		tokio::time::timeout(Duration::from_secs(5), self.entered.notified())
			.await
			.expect("the exec never started");
	}
	/// Release the exec, also one that is not held yet.
	pub fn release(&self) {
		self.released.notify_one();
	}
}

/// Holds the next call that passes here, and no later one.
pub type Gate = Arc<Mutex<Option<Arc<Hold>>>>;
async fn pass(gate: &Gate) {
	let hold = gate.lock().unwrap().take();
	if let Some(hold) = hold {
		hold.pass().await;
	}
}

/// What the container runtime reports for a Task Pod's image and for the
/// Runner's own.
pub const TASK_IMAGE: &str =
	"sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
pub const RUNNER_IMAGE: &str =
	"sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

/// How the isolated launcher of a Script tool's example test ends.
#[derive(Clone, Default)]
pub enum Example {
	/// It runs until the exec's deadline.
	#[default]
	Endless,
	Exit(i64, Vec<u8>),
	/// The connection breaks at once.
	Lost,
}

/// How a program ends, made when it runs.
pub type Ending = fn() -> Execution;
/// A Pod and what the launcher in it read.
type Launched = (Pod, Vec<u8>);
type HeldResult = Arc<Mutex<Option<(String, Arc<Hold>)>>>;
type Proofs = Arc<Mutex<HashMap<String, (String, String, bool)>>>;
type AcpAuthExecs = Arc<Mutex<Vec<(Vec<String>, String)>>>;
#[derive(Clone, Default)]
pub struct Cluster {
	pub cache_decision: Arc<Mutex<String>>,
	pub cache_body: Arc<Mutex<Option<Vec<u8>>>>,
	proofs: Proofs,
	pods: Arc<Mutex<HashMap<String, Pod>>>,
	claims: Arc<Mutex<HashMap<String, PersistentVolumeClaim>>>,
	pub fail_probe: Arc<AtomicBool>,
	pub guest_limit: Arc<Mutex<Option<u64>>>,
	pub sampled_threads: Arc<Mutex<Option<(u64, u64)>>>,
	pub leak_fork_limit: Arc<AtomicBool>,
	pub lose_fork_reply: Arc<AtomicBool>,
	pub fail_image_probe: Arc<AtomicBool>,
	pub fail_stop_for: Arc<Mutex<Option<String>>>,
	/// The command that ends by itself, leaving processes, just before its stop.
	pub leaves_processes: Arc<Mutex<Option<String>>>,
	/// No stop of this command reaches its supervisor.
	pub lose_stop_for: Arc<Mutex<Option<String>>>,
	/// Pod reads never answer once the result of this command was read.
	pub hang_after_result_of: Arc<Mutex<Option<String>>>,
	pub pod_reads_hang: Arc<AtomicBool>,
	pub fail_isolated_retire: Arc<AtomicBool>,
	/// The node guard is not listed and does not answer.
	pub lose_guard: Arc<AtomicBool>,
	/// The Kubernetes read that fails: `pods`, `claims`, `nodes`, `capacities` or `class`.
	pub fail_read: Arc<Mutex<Option<&'static str>>>,
	/// The API status a claim patch answers instead of applying it.
	pub refuse_claim_patch: Arc<Mutex<Option<u16>>>,
	/// Deleted claims stay, as they do while a volume is still unmounted.
	pub keep_deleted_claims: Arc<AtomicBool>,
	pub omit_deleting_claim_uid: Arc<AtomicBool>,
	pub retain_volumes: Arc<AtomicBool>,
	/// What the helper reads from a Task Layer. A default is one empty file.
	pub layer: Arc<Mutex<Option<Vec<u8>>>>,
	pub scratch_root: Arc<Mutex<Option<std::path::PathBuf>>>,
	pub scratch_refusal: Arc<Mutex<Option<Value>>>,
	pub scratch_finished: Gate,
	/// The copy stops after its first chunk until this is notified.
	pub hold_copy: Arc<Mutex<Option<Arc<Notify>>>>,
	/// The connection to the helper breaks after this many bytes.
	pub break_copy: Arc<Mutex<Option<usize>>>,
	pub hold_document: Arc<Mutex<Option<Arc<Hold>>>>,
	/// How the next document programs end instead of succeeding.
	pub document_failure: Arc<Mutex<Option<Ending>>>,
	pub hold_journal: Arc<Mutex<Option<Arc<Hold>>>>,
	pub interactive_permission: Arc<AtomicBool>,
	pub received_permission_answers: Arc<Mutex<Vec<String>>>,
	pub incompatible_peer: Option<&'static str>,
	/// Enforce exact `(pod_uid, container_name, container_id, area_id, epoch, image)`
	/// match against the latest admitted `v2_limits` identity on `terminate` (like real NodeGuard).
	pub strict_guard_identity: Arc<AtomicBool>,
	admitted_guards: Arc<Mutex<HashMap<String, Value>>>,
	/// Exit codes for completed operations instead of the default `stopped` (143).
	completed_exit_codes: Arc<Mutex<HashMap<String, i32>>>,
	/// Override the helper manifest returned by `aidash-pod-helper manifest`.
	pub helper_manifest: Arc<Mutex<Option<Value>>>,
	pub control_readable: Arc<AtomicBool>,
	pub package_report: Arc<Mutex<Option<Value>>>,
	pub fail_finalizer_patch: Arc<AtomicBool>,
	pub termination: Arc<Mutex<Option<Vec<u8>>>>,
	pub fail_binding_patch: Arc<AtomicBool>,
	bindings: Arc<Mutex<HashMap<String, Value>>>,
	/// Fail `aidash-pod-helper manifest` as a transient RPC outage.
	pub fail_helper_manifest: Arc<AtomicBool>,
	/// Replace the Pod UID when `aidash-pod-helper manifest` runs.
	pub replace_on_helper_manifest: Arc<Mutex<Option<String>>>,
	/// What a supervised command has printed to its stdout, by its operation ID.
	pub printed: Arc<Mutex<HashMap<String, Vec<u8>>>>,
	pub commands: Arc<Mutex<Vec<Vec<String>>>>,
	pub acp_inputs: Arc<Mutex<Vec<String>>>,
	pub acp_auth_execs: AcpAuthExecs,
	pub acp_auth_termination: Arc<Mutex<Option<Vec<u8>>>>,
	pub fail_acp_auth_terminate: Arc<AtomicBool>,
	pub acp_auth_hold: Gate,
	/// How long each command run by `exec` may take, in the order they ran.
	pub deadlines: Arc<Mutex<Vec<Duration>>>,
	pub guard_requests: Arc<Mutex<Vec<Value>>>,
	pub resizes: Arc<Mutex<Vec<(String, Value)>>>,
	port_busy: Arc<AtomicBool>,
	/// How a supervised command ended, by its operation ID.
	pub ends: Arc<Mutex<HashMap<String, Value>>>,
	/// The files staged for a Script tool, by their folder.
	pub staged: Arc<Mutex<HashMap<String, Vec<u8>>>>,
	pub example: Arc<Mutex<Example>>,
	/// Hold the next example launcher before returning its outcome.
	pub example_launch: Gate,
	/// What the isolated launchers read, and the Pods they ran in.
	pub examples: Arc<Mutex<Vec<Launched>>>,
	task_pods: Arc<AtomicUsize>,
	/// The helper cannot read the result of this command.
	pub fail_result_for: Arc<Mutex<Option<String>>>,
	/// Hold the next read of the result of this command.
	hold_result_of: HeldResult,
	/// The helper answers `ready` with a failure.
	pub not_ready: Arc<AtomicBool>,
	pub unschedulable: Arc<AtomicBool>,
	/// An ensure that checks the image of its running Pod.
	pub image_status: Gate,
	/// A patch in its exec, after the Runner checked the volume.
	pub patch_exec: Gate,
	/// The Thread wipe count each Pod's helper keeps beside its patch receipts.
	wiped_clears: Arc<Mutex<HashMap<String, u64>>>,
	pub pod_deletion: Gate,
	pub pod_creation: Gate,
	/// Hold immediately after `create()` inserts an isolated Pod, before
	/// `register_allocation()` persists its allocation record.
	pub pod_created: Gate,
	/// Create isolated Pods scheduled on `test` with no published container
	/// IDs and no terminal status.
	pub unstarted_isolated: Arc<AtomicBool>,
	/// Force-remove this Pod on `delete()` instead of setting a deletion
	/// timestamp, simulating disappearance after cleanup intent is recorded.
	pub evict_on_delete: Arc<Mutex<Option<String>>>,
	/// Return this Kubernetes API status code on the next isolated `operation-*`
	/// Pod `create()` without inserting a Pod.
	pub refuse_isolated_create: Arc<Mutex<Option<u16>>>,
	/// Return a non-API transport error on the next isolated `operation-*` Pod
	/// `create()` without inserting a Pod.
	pub fail_isolated_create_ambiguous: Arc<AtomicBool>,
	pub claim_deletion: Gate,
	/// The next Pod patch returns a Pod whose deletion has started.
	pub delete_on_patch: Arc<AtomicBool>,
	/// The next Pod deletion leaves a Pod of the same name with this UID.
	pub replace_on_delete: Arc<Mutex<Option<String>>>,
	/// Claim reads never answer once a claim deletion was accepted.
	pub hang_after_claim_delete: Arc<AtomicBool>,
	claim_reads_hang: Arc<AtomicBool>,
	/// The next Pod creation finds this volume replaced by another one.
	pub replace_claim_on_create: Arc<Mutex<Option<String>>>,
	/// This unbound claim gets its volume while the Runner lists Pods.
	pub bind_on_list: Arc<Mutex<Option<String>>>,
	/// New Pods wait in their `helpers` init container until the guard lets them go.
	pub init_phase: Arc<AtomicBool>,
	/// Keep cloned claims unbound even after a Pod uses them.
	pub hold_clones: Arc<AtomicBool>,
	/// Claims some Pod mounted, now or before.
	mounted: Arc<Mutex<HashSet<String>>>,
	/// Lines the ACP process prints before it dies with exit code 137.
	pub acp_dies_after: Arc<Mutex<Option<Vec<u8>>>>,
	/// Hold a dying ACP process open until its Runner is gone.
	pub acp_hangs: Arc<AtomicBool>,
	/// What the ACP image lists in `/work`.
	pub acp_files: Arc<Mutex<Option<Value>>>,
	/// Hold `acp-job-*` Pods in `Running` until `finish_acp` ends them (ADR 0279).
	pub hold_acp: Arc<AtomicBool>,
	/// Optional non-zero exit code for `acp-job-*` Pods (ADR 0279).
	pub acp_exit_code: Arc<Mutex<Option<i32>>>,
	/// Every applied NetworkPolicy, in order.
	pub policies: Arc<Mutex<Vec<Value>>>,
	/// Every created Pod and claim, in order.
	pub created: Arc<Mutex<Vec<Value>>>,
}
impl Cluster {
	/// A command's result signed like the helper's.
	fn signed(&self, id: &str, run: &str, key: &str, fields: &Value) -> Value {
		let mut result = json!({"protocol_version":"2.1.0","operation_id":id,"run_id":run});
		for (name, value) in fields.as_object().unwrap() {
			result[name] = value.clone();
		}
		result["auth"] = json!(aidash_runner_proof::sign_receipt(&result, key.as_bytes()));
		result
	}
	async fn launch(&self, r: Exec) -> Execution {
		let pod = self.pods.lock().unwrap()[&r.pod].clone();
		self.examples.lock().unwrap().push((pod, r.input));
		let example = self.example.lock().unwrap().clone();
		pass(&self.example_launch).await;
		match example {
			Example::Endless => {
				tokio::time::sleep(r.deadline).await;
				lost("exec deadline elapsed")
			}
			Example::Lost => lost("connection reset"),
			Example::Exit(0, stdout) => output(stdout),
			Example::Exit(code, stdout) => Execution {
				outcome: Outcome::Remote(Box::new(
					serde_json::from_value(json!({"status":"Failure","reason":"NonZeroExitCode",
						"details":{"causes":[{"reason":"ExitCode","message":code.to_string()}]}}))
					.unwrap(),
				)),
				..output(stdout)
			},
		}
	}
	/// Hold the next call at `gate`.
	pub fn arm(gate: &Gate) -> Arc<Hold> {
		let hold = Arc::new(Hold::default());
		*gate.lock().unwrap() = Some(hold.clone());
		hold
	}
	/// Hold the next read of the result of `operation`.
	pub fn hold_result(&self, operation: &str) -> Arc<Hold> {
		let hold = Arc::new(Hold::default());
		*self.hold_result_of.lock().unwrap() = Some((operation.to_owned(), hold.clone()));
		hold
	}
	pub fn claim_names(&self) -> Vec<String> {
		self.claims.lock().unwrap().keys().cloned().collect()
	}
	/// External Agent claims bind like `WaitForFirstConsumer` claims: a clone only
	/// while a Pod uses it, and a master profile from its first Pod on.
	fn unbound(&self, claim: &PersistentVolumeClaim) -> bool {
		let name = claim.name_any();
		if name.starts_with("acp-profile-") && !name.starts_with("acp-profile-job-") {
			return !self.mounted.lock().unwrap().contains(&name);
		}
		claim.spec.as_ref().is_some_and(|s| s.data_source.is_some())
			&& (self.hold_clones.load(Ordering::SeqCst)
				|| !self
					.pods
					.lock()
					.unwrap()
					.values()
					.any(|p| mounts(p).contains(&name)))
	}
	/// Replace a volume by an empty one with the same name and labels.
	pub fn recreate_claim(&self, name: &str) -> String {
		let uid = uuid::Uuid::new_v4().to_string();
		let mut claims = self.claims.lock().unwrap();
		let claim = claims.get_mut(name).unwrap();
		claim.metadata.uid = Some(uid.clone());
		claim.spec.get_or_insert_default().volume_name = Some(uid.clone());
		uid
	}
	pub fn mark_deleting(&self, name: &str) {
		let mut pods = self.pods.lock().unwrap();
		pods.get_mut(name).unwrap().metadata.deletion_timestamp = deleting();
	}
	pub fn put_claim(&self, claim: PersistentVolumeClaim) {
		self.claims.lock().unwrap().insert(claim.name_any(), claim);
	}
	pub fn lose_claim(&self, name: &str) {
		self.claims.lock().unwrap().remove(name).unwrap();
	}
	/// A Pod mounted the claim, so it has a volume now.
	pub fn bind(&self, name: &str) {
		let mut claims = self.claims.lock().unwrap();
		let claim = claims.get_mut(name).unwrap();
		claim.status.get_or_insert_default().phase = Some("Bound".into());
		claim.spec.get_or_insert_default().volume_name = claim.metadata.uid.clone();
	}
	pub fn only_stage_started(&self, name: &str, id: Option<String>) {
		let mut pods = self.pods.lock().unwrap();
		let status = pods.get_mut(name).unwrap().status.as_mut().unwrap();
		let stage = &mut status.container_statuses.as_mut().unwrap()[0];
		stage.name = "stage".into();
		stage.container_id = id;
	}
	pub fn evict(&self, name: &str) {
		let removed = self.pods.lock().unwrap().remove(name).unwrap();
		if let Some(uid) = removed.metadata.uid.as_deref() {
			self.gc_owned_claims(uid);
		}
	}
	fn gc_owned_claims(&self, pod_uid: &str) {
		let mut claims = self.claims.lock().unwrap();
		if self.keep_deleted_claims.load(Ordering::SeqCst) {
			for claim in claims.values_mut() {
				if claim
					.metadata
					.owner_references
					.iter()
					.flatten()
					.any(|owner| owner.uid == pod_uid)
				{
					claim.metadata.deletion_timestamp = deleting();
				}
			}
			return;
		}
		claims.retain(|_, claim| {
			!claim
				.metadata
				.owner_references
				.iter()
				.flatten()
				.any(|owner| owner.uid == pod_uid)
		});
	}
	pub fn complete(&self, operation: &str, code: i32) {
		self.completed_exit_codes
			.lock()
			.unwrap()
			.insert(operation.to_owned(), code);
		self.finish(operation);
	}
	/// The process of an operation ended, and nobody has asked for it yet.
	pub fn finish(&self, operation: &str) {
		let mut proofs = self.proofs.lock().unwrap();
		proofs.get_mut(operation).unwrap().2 = true;
		if self.leaves_processes.lock().unwrap().as_deref() == Some(operation) {
			let (run, key, _) = proofs[operation].clone();
			proofs.insert(format!("{operation}.left"), (run, key, false));
		}
	}
	/// Transition a held `acp-job-*` Pod to `Succeeded` (exit_code == 0) or
	/// `Failed` (non-zero) with terminal container timestamps for billing receipts.
	pub fn finish_acp(&self, name: &str, exit_code: i32) {
		let mut pods = self.pods.lock().unwrap();
		if let Some(pod) = pods.get_mut(name) {
			let phase = if exit_code == 0 {
				"Succeeded"
			} else {
				"Failed"
			};
			pod.status = Some(
				serde_json::from_value(json!({
					"phase": phase,
					"startTime": "2026-12-01T00:00:00Z",
					"containerStatuses": [{
						"name": "acp",
						"containerID": format!("containerd://{}", "a".repeat(64)),
						"ready": false,
						"restartCount": 0,
						"image": "runner",
						"imageID": "runner",
						"state": {
							"terminated": {
								"exitCode": exit_code,
								"finishedAt": "2026-12-01T00:00:05Z",
							}
						}
					}]
				}))
				.unwrap(),
			);
			revise(&mut pod.metadata);
		}
	}
	/// The Pod's sandbox ended and Kubernetes still lists it.
	pub fn finish_task(&self, name: &str, phase: &str) {
		let mut pods = self.pods.lock().unwrap();
		let pod = pods.get_mut(name).unwrap();
		ended(pod);
		pod.metadata.deletion_timestamp = None;
		let status = pod.status.as_mut().unwrap();
		status.phase = Some(phase.into());
		if phase == "Succeeded" {
			for container in status.container_statuses.iter_mut().flatten() {
				container
					.state
					.as_mut()
					.unwrap()
					.terminated
					.as_mut()
					.unwrap()
					.exit_code = 0;
			}
		}
	}
	pub fn finish_time(&self, name: &str, time: Option<&str>) {
		let mut pods = self.pods.lock().unwrap();
		let pod = pods.get_mut(name).unwrap();
		let status = pod.status.as_mut().unwrap();
		let container = &mut status.container_statuses.as_mut().unwrap()[0];
		let end = container
			.state
			.as_mut()
			.unwrap()
			.terminated
			.as_mut()
			.unwrap();
		end.finished_at = serde_json::from_value(json!(time)).unwrap();
		revise(&mut pod.metadata);
	}
	pub fn crash(&self, name: &str) {
		let mut pods = self.pods.lock().unwrap();
		pods.get_mut(name).unwrap().status.as_mut().unwrap().phase = Some("Failed".into());
	}
	/// The memory limit killed the whole sandbox of the Pod.
	pub fn exhaust_memory(&self, name: &str) {
		let mut pods = self.pods.lock().unwrap();
		let pod = pods.get_mut(name).unwrap();
		let status = pod.status.as_mut().unwrap();
		status.phase = Some("Failed".into());
		status.container_statuses.as_mut().unwrap()[0].state = Some(
			serde_json::from_value(
				json!({"terminated":{"exitCode":137,"reason":"OOMKilled","finishedAt":"2026-12-01T00:00:07Z"}}),
			)
			.unwrap(),
		);
		revise(&mut pod.metadata);
	}
	pub fn mark_evicted(&self, name: &str) {
		let mut pods = self.pods.lock().unwrap();
		let pod = pods.get_mut(name).unwrap();
		let status = pod.status.as_mut().unwrap();
		status.phase = Some("Failed".into());
		status.reason = Some("Evicted".into());
		status.message = Some("The node was low on resource: ephemeral-storage.".into());
		revise(&mut pod.metadata);
	}
	/// The Pod's sandbox runs, but its helper has not answered yet.
	pub fn starting(&self, name: &str) {
		let mut pods = self.pods.lock().unwrap();
		let status = pods.get_mut(name).unwrap().status.as_mut().unwrap();
		status.conditions.as_mut().unwrap()[0].status = "False".into();
	}
	pub fn set_identity(&self, name: &str, uid: Option<String>, node: Option<String>) {
		let mut pods = self.pods.lock().unwrap();
		let pod = pods.get_mut(name).unwrap();
		pod.metadata.uid = uid;
		pod.spec.as_mut().unwrap().node_name = node;
	}
	pub fn pod(&self, name: &str) -> Option<Pod> {
		self.pods.lock().unwrap().get(name).cloned()
	}
	pub fn claim(&self, name: &str) -> Option<PersistentVolumeClaim> {
		self.claims.lock().unwrap().get(name).cloned()
	}
	/// Kubernetes gives this Pod up because its Node is gone.
	pub fn lose_node_of(&self, name: &str) {
		node_lost(self.pods.lock().unwrap().get_mut(name).unwrap());
	}
	fn readable(&self, kind: &str) -> Result<()> {
		anyhow::ensure!(
			*self.fail_read.lock().unwrap() != Some(kind),
			"simulated {kind} API failure"
		);
		Ok(())
	}
}
fn deleting() -> Option<k8s_openapi::apimachinery::pkg::apis::meta::v1::Time> {
	Some(serde_json::from_value(json!("2026-12-22T00:00:00Z")).unwrap())
}
fn mounts(pod: &Pod) -> Vec<String> {
	let pod_name = pod.metadata.name.as_deref();
	pod.spec
		.iter()
		.flat_map(|s| s.volumes.iter().flatten())
		.filter_map(|v| {
			if let Some(pvc) = v.persistent_volume_claim.as_ref() {
				return Some(pvc.claim_name.clone());
			}
			if v.ephemeral.is_some() {
				return pod_name.map(|name| format!("{name}-{}", v.name));
			}
			None
		})
		.collect()
}
/// Whether labels satisfy every term: `key` asks for the label, `key=value`
/// for its value. An empty selector takes every object.
fn selected(meta: &ObjectMeta, selector: &str) -> bool {
	let label = |key: &str| meta.labels.as_ref().and_then(|labels| labels.get(key));
	selector.is_empty()
		|| selector.split(',').all(|term| match term.split_once('=') {
			Some((key, value)) => label(key).is_some_and(|held| held == value),
			None => label(term).is_some(),
		})
}
/// Check the fence of a command as the guest does, and take it off.
fn unfence(command: &mut Vec<String>) -> bool {
	if command.get(1).is_none_or(|s| s != "fenced-exec") {
		return false;
	}
	let binding: Value = serde_json::from_str(&command[2]).unwrap();
	assert!(binding["pod_generation"].as_u64().unwrap() > 0);
	assert!(
		command[3].parse::<u64>().unwrap()
			> std::time::SystemTime::now()
				.duration_since(std::time::UNIX_EPOCH)
				.unwrap()
				.as_secs()
	);
	command.drain(..4);
	true
}
/// A patch that names an object version applies to that version only.
fn precondition(meta: &ObjectMeta, patch: &Value) -> Result<()> {
	let named = &patch["metadata"];
	for (key, held) in [
		("uid", &meta.uid),
		("resourceVersion", &meta.resource_version),
	] {
		if !named[key].is_null() && json!(held) != named[key] {
			return Err(api_error(409));
		}
	}
	Ok(())
}
fn revise(meta: &mut ObjectMeta) {
	let version = meta.resource_version.as_deref().unwrap_or("0");
	meta.resource_version = Some((version.parse::<u64>().unwrap() + 1).to_string());
}
fn api_error(code: u16) -> anyhow::Error {
	kube::Error::Api(Box::new(kube::core::Status {
		code,
		..Default::default()
	}))
	.into()
}
fn lost(reason: &str) -> Execution {
	Execution {
		stdout: Output::default(),
		stderr: Output::default(),
		outcome: Outcome::Unknown(reason.into()),
	}
}
fn ready(mut pod: Pod) -> Pod {
	let image = if pod.name_any().starts_with("operation-") {
		format!("registry/runner@{RUNNER_IMAGE}")
	} else {
		"runner".into()
	};
	pod.metadata.uid = Some("00000000-0000-0000-0000-000000000012".into());
	pod.metadata.resource_version = Some("1".into());
	pod.spec.get_or_insert_default().node_name = Some("test".into());
	let mut statuses = vec![
		json!({"containerID":format!("containerd://{}","a".repeat(64)),"name":"execution","ready":true,"restartCount":0,"image":"runner","imageID":image,"state":{"running":{}}}),
	];
	if pod
		.spec
		.as_ref()
		.is_some_and(|s| s.containers.iter().any(|c| c.name == "acp-auth"))
	{
		statuses.push(json!({"containerID":format!("containerd://{}","c".repeat(64)),"name":"acp-auth","ready":true,"restartCount":0,"image":"acp","imageID":"acp","state":{"running":{}}}));
	}
	pod.status=Some(serde_json::from_value(json!({"phase":"Running","podIP":"10.0.0.1","conditions":[{"type":"Ready","status":"True"}],"containerStatuses":statuses})).unwrap());
	// Kubernetes reports only the containers a Pod has.
	if pod.spec.iter().any(|s| s.init_containers.is_some()) {
		pod.status.get_or_insert_default().init_container_statuses = Some(serde_json::from_value(json!([{"name":"image-root","ready":true,"restartCount":0,"image":"test/image","imageID":format!("docker.io/test/image@{TASK_IMAGE}")}])).unwrap());
	}
	pod
}
/// A deleted Pod that a finalizer still holds: its containers have ended.
fn ended(pod: &mut Pod) {
	pod.metadata.deletion_timestamp = deleting();
	let names: Vec<_> = pod
		.spec
		.iter()
		.flat_map(|s| &s.containers)
		.map(|c| c.name.clone())
		.collect();
	let init = pod.spec.iter().flat_map(|s| s.init_containers.iter().flatten()).map(|c| json!({"name":c.name,"ready":false,"restartCount":0,"image":"test","imageID":"test","state":{"terminated":{"exitCode":0,"finishedAt":"2026-12-01T00:00:01Z"}}})).collect::<Vec<_>>();
	let status = pod.status.get_or_insert_default();
	if !init.is_empty() {
		status.init_container_statuses = Some(serde_json::from_value(json!(init)).unwrap());
	}
	status.start_time = Some(serde_json::from_value(json!("2026-12-01T00:00:00Z")).unwrap());
	status.container_statuses = Some(serde_json::from_value(json!(names.iter().map(|name| json!({"containerID":format!("containerd://{}","a".repeat(64)),"name":name,"ready":false,"restartCount":0,"image":"runner","imageID":"runner","state":{"terminated":{"exitCode":137,"finishedAt":"2026-12-01T00:00:07Z"}}})).collect::<Vec<_>>())).unwrap());
	revise(&mut pod.metadata);
}
/// A Pod that Kubernetes gave up because its Node is gone. Its containers never
/// report an end.
fn node_lost(pod: &mut Pod) {
	pod.metadata.deletion_timestamp = deleting();
	let status = pod.status.get_or_insert_default();
	status.phase = Some("Failed".into());
	status.conditions = Some(
		serde_json::from_value(
			json!([{"type":"DisruptionTarget","status":"True","reason":"DeletionByPodGC"}]),
		)
		.unwrap(),
	);
	revise(&mut pod.metadata);
}
/// A Pod whose volumes are mounted and whose first init container runs.
fn initializing(mut pod: Pod) -> Pod {
	pod.status = Some(serde_json::from_value(json!({"phase":"Pending","initContainerStatuses":[{"containerID":format!("containerd://{}","b".repeat(64)),"name":"helpers","ready":false,"restartCount":0,"image":"runner","imageID":"runner","state":{"running":{}}}]})).unwrap());
	pod
}
#[async_trait::async_trait]
impl KubeTransport for Cluster {
	async fn node_memory(&self, name: &str) -> Result<u64> {
		anyhow::ensure!(name == "test");
		Ok(16 << 30)
	}
	fn namespace(&self, _: &str) -> Option<Arc<dyn KubeTransport>> {
		Some(Arc::new(self.clone()))
	}
	async fn create(&self, pod: &Pod) -> Result<Pod> {
		pass(&self.pod_creation).await;
		if pod.name_any().starts_with("operation-") {
			if let Some(code) = self.refuse_isolated_create.lock().unwrap().take() {
				return Err(api_error(code));
			}
			if self
				.fail_isolated_create_ambiguous
				.swap(false, Ordering::SeqCst)
			{
				anyhow::bail!("simulated transport failure during isolated Pod create");
			}
		}
		let replaced = self.replace_claim_on_create.lock().unwrap().take();
		if let Some(claim) = replaced {
			self.recreate_claim(&claim);
		}
		self.created.lock().unwrap().push(json!(pod));
		self.mounted.lock().unwrap().extend(mounts(pod));
		// The storage class waits for the first Pod before it binds a claim.
		for name in mounts(pod) {
			let waiting = self.claim(&name).is_some_and(|claim| {
				claim.status.and_then(|s| s.phase).as_deref() == Some("Pending")
			});
			if waiting {
				self.bind(&name);
			}
		}
		let mut p = ready(pod.clone());
		if p.name_any().starts_with("acp-job-") && !self.hold_acp.load(Ordering::SeqCst) {
			let exit_code = self.acp_exit_code.lock().unwrap().unwrap_or(0);
			let phase = if exit_code == 0 {
				"Succeeded"
			} else {
				"Failed"
			};
			p.status = Some(
				serde_json::from_value(json!({
					"phase": phase,
					"startTime": "2026-12-01T00:00:00Z",
					"containerStatuses": [{
						"name": "acp",
						"containerID": format!("containerd://{}", "a".repeat(64)),
						"ready": false,
						"restartCount": 0,
						"image": "runner",
						"imageID": "runner",
						"state": {
							"terminated": {
								"exitCode": exit_code,
								"finishedAt": "2026-12-01T00:00:05Z",
							}
						}
					}]
				}))
				.unwrap(),
			);
		}
		if p.name_any().starts_with("aidash-image-probe-") {
			let phase = if self.fail_image_probe.load(Ordering::SeqCst) {
				"Failed"
			} else {
				"Succeeded"
			};
			if let Some(st) = p.status.as_mut() {
				st.phase = Some(phase.into());
			}
		}
		let p = {
			let mut pods = self.pods.lock().unwrap();
			anyhow::ensure!(!pods.contains_key(&p.name_any()));
			// Kubernetes never gives a second Task Pod the UID of the first.
			if p.name_any().starts_with("operation-")
				|| p.name_any().starts_with("acp-job-")
				|| p.labels().contains_key("aidash.run/checkpoint")
				|| p.labels().contains_key("aidash.run/task-layer")
					&& self.task_pods.fetch_add(1, Ordering::SeqCst) > 0
			{
				p.metadata.uid = Some(uuid::Uuid::new_v4().to_string());
			}
			if self.init_phase.load(Ordering::SeqCst)
				&& p.spec.as_ref().is_some_and(|s| s.init_containers.is_some())
			{
				p = initializing(p);
			}
			if self.unschedulable.load(Ordering::SeqCst)
				&& p.labels().contains_key("aidash.run/task-layer")
			{
				p.spec.as_mut().unwrap().node_name = None;
				p.status = Some(
					serde_json::from_value(json!({
						"phase":"Pending",
						"conditions":[{"type":"PodScheduled","status":"False","reason":"Unschedulable"}]
					}))
					.unwrap(),
				);
			}
			if self.unstarted_isolated.load(Ordering::SeqCst)
				&& p.name_any().starts_with("operation-")
			{
				p.status = Some(serde_json::from_value(json!({"phase": "Pending"})).unwrap());
			}
			pods.insert(p.name_any(), p.clone());
			p
		};
		if p.name_any().starts_with("operation-") {
			pass(&self.pod_created).await;
		}
		// Synthesize Kubernetes CSI Generic Ephemeral Volume PVCs (`<pod-name>-<vol>`)
		// with OwnerReference pointing to the Pod (ADR 0278).
		let pod_name = p.name_any();
		let pod_uid = p.metadata.uid.clone().unwrap_or_default();
		for volume in p.spec.iter().flat_map(|spec| spec.volumes.iter().flatten()) {
			if let Some(tmpl) = volume
				.ephemeral
				.as_ref()
				.and_then(|e| e.volume_claim_template.as_ref())
			{
				let claim_name = format!("{pod_name}-{}", volume.name);
				let mut claims = self.claims.lock().unwrap();
				if let Some(existing) = claims.get_mut(&claim_name) {
					if existing.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Pending")
					{
						existing.status.get_or_insert_default().phase = Some("Bound".into());
						existing.spec.get_or_insert_default().volume_name =
							existing.metadata.uid.clone();
					}
					existing
						.metadata
						.owner_references
						.get_or_insert_default()
						.push(
							k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
								api_version: "v1".into(),
								kind: "Pod".into(),
								name: pod_name.clone(),
								uid: pod_uid.clone(),
								controller: Some(true),
								block_owner_deletion: Some(true),
							},
						);
				} else {
					let uid = uuid::Uuid::new_v4().to_string();
					let mut spec = tmpl.spec.clone();
					spec.volume_name = Some(uid.clone());
					let req = spec
						.resources
						.as_ref()
						.and_then(|r| r.requests.as_ref())
						.cloned();
					let mut meta = tmpl.metadata.clone().unwrap_or_default();
					meta.name = Some(claim_name.clone());
					meta.uid = Some(uid);
					meta.resource_version = Some("1".into());
					meta.owner_references = Some(vec![
						k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
							api_version: "v1".into(),
							kind: "Pod".into(),
							name: pod_name.clone(),
							uid: pod_uid.clone(),
							controller: Some(true),
							block_owner_deletion: Some(true),
						},
					]);
					let pvc = PersistentVolumeClaim {
						metadata: meta,
						spec: Some(spec),
						status: Some(k8s_openapi::api::core::v1::PersistentVolumeClaimStatus {
							phase: Some("Bound".into()),
							capacity: req,
							..Default::default()
						}),
					};
					claims.insert(claim_name, pvc);
				}
			}
		}
		Ok(p)
	}
	async fn get(&self, name: &str) -> Result<Option<Pod>> {
		self.readable("get")?;
		if self.pod_reads_hang.load(Ordering::SeqCst) {
			std::future::pending::<()>().await;
		}
		let mut pod = self.pod(name);
		if let Some(p) = pod.as_mut() {
			let used: Vec<_> = mounts(p).iter().filter_map(|c| self.claim(c)).collect();
			if used.iter().any(|c| self.unbound(c)) {
				p.status = Some(Default::default());
			}
		}
		Ok(pod)
	}
	async fn list(&self, labels: &str) -> Result<Vec<Pod>> {
		if labels.contains("guard") {
			if self.lose_guard.load(Ordering::SeqCst) {
				return Ok(vec![]);
			}
			return Ok(vec![ready(serde_json::from_value(
				json!({"metadata":{"name":"guard"}}),
			)?)]);
		}
		self.readable("pods")?;
		if let Some(claim) = self.bind_on_list.lock().unwrap().take() {
			self.bind(&claim);
		}
		Ok(self
			.pods
			.lock()
			.unwrap()
			.values()
			.filter(|p| selected(&p.metadata, labels))
			.cloned()
			.collect())
	}
	async fn delete(&self, name: &str, uid: &str, _: Duration) -> Result<()> {
		if name.starts_with("operation-") && self.fail_isolated_retire.load(Ordering::SeqCst) {
			anyhow::bail!("simulated retirement failure");
		}
		pass(&self.pod_deletion).await;
		let mut removed_uid = None;
		{
			let mut pods = self.pods.lock().unwrap();
			if let Some(p) = pods.get(name) {
				anyhow::ensure!(p.metadata.uid.as_deref() == Some(uid));
			}
			if self.evict_on_delete.lock().unwrap().as_deref() == Some(name) {
				if let Some(pod) = pods.remove(name) {
					removed_uid = pod.metadata.uid.clone();
				}
			} else if let Some(held) = pods.get_mut(name)
				&& !held.finalizers().is_empty()
			{
				if held.metadata.deletion_timestamp.is_none() {
					if held.status.as_ref().is_some_and(|s| {
						s.start_time.is_some()
							&& matches!(s.phase.as_deref(), Some("Failed" | "Succeeded"))
					}) {
						held.metadata.deletion_timestamp = deleting();
						revise(&mut held.metadata);
					} else {
						ended(held);
					}
				}
				anyhow::bail!("the Pod still exists");
			} else if let Some(mut pod) = pods.remove(name) {
				removed_uid = pod.metadata.uid.clone();
				if let Some(successor) = self.replace_on_delete.lock().unwrap().take() {
					pod.metadata.uid = Some(successor);
					pods.insert(name.into(), pod);
				}
			}
		}
		if let Some(uid) = removed_uid {
			self.gc_owned_claims(&uid);
		}
		Ok(())
	}
	async fn patch(&self, name: &str, patch: Value) -> Result<Pod> {
		let mut pods = self.pods.lock().unwrap();
		let pod = pods.get_mut(name).unwrap();
		precondition(&pod.metadata, &patch)?;
		if patch["metadata"]["annotations"]["aidash.run/task-placement"].is_string() {
			assert!(patch["metadata"]["resourceVersion"].is_string());
			assert!(patch["metadata"]["uid"].is_string());
			if self.fail_binding_patch.swap(false, Ordering::SeqCst) {
				anyhow::bail!("lost placement patch");
			}
		}
		let finalizers = patch["metadata"].get("finalizers").cloned();
		if finalizers.is_some() && self.fail_finalizer_patch.load(Ordering::SeqCst) {
			anyhow::bail!("finalizer patch unavailable");
		}
		pod.merge_from(serde_json::from_value(patch)?);
		if let Some(finalizers) = finalizers {
			// A merge patch replaces a list; `merge_from` appends to it.
			pod.metadata.finalizers = serde_json::from_value(finalizers)?;
			if pod.finalizers().is_empty() && pod.metadata.deletion_timestamp.is_some() {
				let removed = pods.remove(name).unwrap();
				if let Some(successor) = self.replace_on_delete.lock().unwrap().take() {
					let mut replacement = ready(removed.clone());
					replacement.metadata.uid = Some(successor);
					replacement.metadata.deletion_timestamp = None;
					pods.insert(name.into(), replacement);
				}
				drop(pods);
				self.gc_owned_claims(removed.metadata.uid.as_deref().unwrap());
				return Ok(removed);
			}
		}
		revise(&mut pod.metadata);
		if self.delete_on_patch.swap(false, Ordering::SeqCst) {
			pod.metadata.deletion_timestamp = deleting();
		}
		Ok(pod.clone())
	}
	async fn resize(&self, name: &str, patch: Value) -> Result<Pod> {
		let pod = self.patch(name, patch.clone()).await?;
		self.resizes.lock().unwrap().push((name.to_owned(), patch));
		Ok(pod)
	}
	fn watch(&self, _: &str) -> Watch {
		Box::pin(futures::stream::pending())
	}
	async fn volume(&self, name: &str) -> Result<Option<PersistentVolume>> {
		let claims = self.claims.lock().unwrap();
		let Some(pvc) = claims
			.values()
			.find(|p| p.spec.as_ref().and_then(|s| s.volume_name.as_deref()) == Some(name))
		else {
			return Ok(None);
		};
		let policy = if self.retain_volumes.load(Ordering::SeqCst) {
			"Retain"
		} else {
			"Delete"
		};
		let mut pv = json!({"metadata":{"name":name},"spec":{"persistentVolumeReclaimPolicy":policy,"claimRef":{"name":pvc.metadata.name,"uid":pvc.metadata.uid,"namespace":"sandbox"}}});
		if let Some(class) = storage_class(pvc) {
			pv["spec"]["storageClassName"] = json!(class);
			pv["spec"]["csi"] = json!({"driver":"pd.csi.storage.gke.io","volumeHandle":name});
		}
		Ok(Some(serde_json::from_value(pv)?))
	}
	async fn get_claim(&self, name: &str) -> Result<Option<PersistentVolumeClaim>> {
		if self.claim_reads_hang.load(Ordering::SeqCst) {
			std::future::pending::<()>().await;
		}
		let mut claim = self.claim(name);
		if let Some(c) = claim.as_mut()
			&& c.metadata.deletion_timestamp.is_some()
			&& self.omit_deleting_claim_uid.load(Ordering::SeqCst)
		{
			c.metadata.uid = None;
		}
		if let Some(c) = claim.as_mut()
			&& self.unbound(c)
		{
			c.status.get_or_insert_default().phase = Some("Pending".into());
		}
		Ok(claim)
	}
	async fn list_claims(&self, labels: &str) -> Result<Vec<PersistentVolumeClaim>> {
		self.readable("claims")?;
		Ok(self
			.claims
			.lock()
			.unwrap()
			.values()
			.filter(|p| selected(&p.metadata, labels))
			.cloned()
			.collect())
	}
	async fn create_claim(&self, p: &PersistentVolumeClaim) -> Result<PersistentVolumeClaim> {
		self.created.lock().unwrap().push(json!(p));
		let mut p = p.clone();
		p.metadata.uid = Some(uuid::Uuid::new_v4().to_string());
		p.metadata.resource_version = Some("1".into());
		p.spec.get_or_insert_default().volume_name = p.metadata.uid.clone();
		let req = p
			.spec
			.as_ref()
			.and_then(|s| s.resources.as_ref())
			.and_then(|r| r.requests.as_ref())
			.cloned();
		let st = p.status.get_or_insert_default();
		st.phase = Some("Bound".into());
		st.capacity = req;
		self.claims.lock().unwrap().insert(p.name_any(), p.clone());
		Ok(p)
	}
	async fn patch_claim(&self, name: &str, patch: Value) -> Result<PersistentVolumeClaim> {
		let mut claims = self.claims.lock().unwrap();
		let claim = claims
			.get_mut(name)
			.ok_or_else(|| anyhow::anyhow!("missing claim"))?;
		if let Some(code) = *self.refuse_claim_patch.lock().unwrap() {
			return Err(api_error(code));
		}
		precondition(&claim.metadata, &patch)?;
		let meta = &mut claim.metadata;
		for (named, held) in [
			("labels", &mut meta.labels),
			("annotations", &mut meta.annotations),
		] {
			for (key, value) in patch["metadata"][named].as_object().into_iter().flatten() {
				let value = value.as_str().unwrap().to_owned();
				held.get_or_insert_default().insert(key.clone(), value);
			}
		}
		revise(&mut claim.metadata);
		if let Some(storage) = patch["spec"]["resources"]["requests"]["storage"].as_str() {
			let qty = k8s_openapi::apimachinery::pkg::api::resource::Quantity(storage.into());
			claim
				.spec
				.get_or_insert_default()
				.resources
				.get_or_insert_default()
				.requests
				.get_or_insert_default()
				.insert("storage".into(), qty.clone());
			// Only the driver of a storage class grows the volume itself.
			if storage_class(claim).is_some() {
				claim
					.status
					.get_or_insert_default()
					.capacity
					.get_or_insert_default()
					.insert("storage".into(), qty);
			}
		}
		Ok(claim.clone())
	}
	async fn get_storage_class(&self, name: &str) -> Result<Option<Value>> {
		self.readable("class")?;
		if name == "csi" {
			return Ok(Some(json!({
				"metadata": {"name": "csi"},
				"provisioner": "pd.csi.storage.gke.io",
				"allowVolumeExpansion": true,
				"reclaimPolicy": if self.retain_volumes.load(Ordering::SeqCst) { "Retain" } else { "Delete" },
			})));
		}
		Ok(None)
	}
	async fn list_csi_storage_capacities(&self) -> Result<Vec<Value>> {
		self.readable("capacities")?;
		Ok(vec![json!({
			"storageClassName": "csi",
			"capacity": "10Gi",
		})])
	}
	async fn list_nodes(&self) -> Result<Vec<Value>> {
		self.readable("nodes")?;
		Ok(vec![
			json!({"metadata": {"name": "test", "labels": {"kubernetes.io/hostname": "test"}}}),
		])
	}
	async fn delete_claim(&self, name: &str, uid: &str) -> Result<()> {
		pass(&self.claim_deletion).await;
		if self.hang_after_claim_delete.load(Ordering::SeqCst) {
			self.claim_reads_hang.store(true, Ordering::SeqCst);
			return Ok(());
		}
		let mut claims = self.claims.lock().unwrap();
		if let Some(p) = claims.get_mut(name) {
			anyhow::ensure!(p.metadata.uid.as_deref() == Some(uid));
			if self.keep_deleted_claims.load(Ordering::SeqCst) {
				p.metadata.deletion_timestamp = deleting();
				return Ok(());
			}
		}
		claims.remove(name);
		Ok(())
	}
	async fn apply_policy(&self, policy: &NetworkPolicy) -> Result<()> {
		self.policies.lock().unwrap().push(json!(policy));
		Ok(())
	}
	async fn exec(&self, mut r: Exec) -> Execution {
		self.commands.lock().unwrap().push(r.command.clone());
		self.deadlines.lock().unwrap().push(r.deadline);
		if r.command.get(1).is_some_and(|s| s == "fenced-exec")
			&& r.command.last().is_some_and(|s| s == "ready")
			&& self.bindings.lock().unwrap().get(&r.pod)
				!= Some(&serde_json::from_str::<Value>(&r.command[2]).unwrap())
		{
			return failed();
		}
		let fenced = unfence(&mut r.command);
		if r.container == "acp-auth" {
			let stdin = String::from_utf8_lossy(&r.input).into_owned();
			self.acp_auth_execs
				.lock()
				.unwrap()
				.push((r.command.clone(), stdin));
			if r.command == ["/usr/local/bin/aidash-acp", "terminate-all"] {
				if self.fail_acp_auth_terminate.load(Ordering::SeqCst) {
					return failed();
				}
				if let Some(bytes) = self.acp_auth_termination.lock().unwrap().clone() {
					return output(bytes);
				}
				return output(br#"{"terminated":1,"confirmed":true}"#.to_vec());
			}
			pass(&self.acp_auth_hold).await;
			return output(vec![]);
		}
		if r.container == "acp" || r.command.get(3).is_some_and(|s| s == "acp") {
			self.acp_inputs
				.lock()
				.unwrap()
				.push(String::from_utf8(r.input.clone()).unwrap());
		}
		if matches!(
			r.command.get(1).map(String::as_str),
			Some("scratch-fingerprint" | "scratch-restore" | "packages")
		) {
			assert!(fenced);
			return self.scratch_helper(r).await;
		}
		let cmd = r.command.join(" ");
		let mut payload = serde_json::from_slice::<Value>(&r.input).unwrap_or(Value::Null);
		if cmd.contains("script_launch.py") && r.command.last().is_some_and(|s| s == "stdin") {
			return self.launch(r).await;
		}
		if r.command.get(1).is_some_and(|s| s == "guest-exec")
			&& let Some(folder) = r.command.last().filter(|s| s.contains("aidash-script-"))
		{
			let mut staged = self.staged.lock().unwrap();
			if r.input.is_empty() {
				staged.remove(folder);
			} else {
				staged.insert(folder.clone(), r.input.clone());
			}
			return output(vec![]);
		}
		let result = if self.incompatible_peer.is_some_and(|peer| {
			cmd.contains(peer)
				&& (cmd.ends_with("--capabilities") || cmd.ends_with("-helper manifest"))
		}) {
			json!({"protocol_version":"99.0.0","capabilities":[]})
		} else if cmd == "/usr/local/bin/aidash-acp --capabilities" {
			json!({"protocol_version":"1.0.0","capabilities":["account_sign_in","job_files","acp_process"]})
		} else if cmd == "/usr/local/bin/aidash-acp files manifest"
			&& let Some(files) = self.acp_files.lock().unwrap().clone()
		{
			files
		} else if cmd == "/opt/aidash/aidash-node-guard --capabilities" {
			json!({"protocol_version":"1.0.0","capabilities":["freeze","limits","read","terminate","v2_limits","v2_ready","node-cache","space-stream"]})
		} else if cmd == "/opt/aidash/aidash-sandbox-tools --capabilities" {
			json!({"protocol_version":"1.0.0","capabilities":["browser","render","overlay"]})
		} else if cmd.contains("node-guard") {
			if self.lose_guard.load(Ordering::SeqCst) {
				let mut lost = output(vec![]);
				lost.outcome = Outcome::Unknown("node guard lost".into());
				return lost;
			}
			self.guard_requests.lock().unwrap().push(payload.clone());
			match payload["action"].as_str() {
				Some("v2_limits") => {
					if let Some(uid) = payload["pod_uid"].as_str() {
						self.admitted_guards
							.lock()
							.unwrap()
							.insert(uid.to_owned(), payload.clone());
					}
					let n = self.guest_limit.lock().unwrap().unwrap_or(128);
					json!({"host_tasks":64 + n * 3,"guest_processes":n,"swap_bytes":0})
				}
				Some("v2_ready") => {
					let mut pods = self.pods.lock().unwrap();
					if let Some(pod) = pods.get_mut(payload["pod_name"].as_str().unwrap()) {
						pod.status = ready(pod.clone()).status;
					}
					json!({"ready":true})
				}
				Some("v2_usage") => json!({"memory_current_bytes":500 << 20,"cpu_usage_usec":1000}),
				Some("v2_storage_usage") => {
					json!({"capacity_bytes":4294967296_u64,"used_bytes":1073741824_u64,"available_bytes":3221225472_u64})
				}
				Some("limits") => {
					if let Some(uid) = payload["pod_uid"].as_str() {
						self.admitted_guards
							.lock()
							.unwrap()
							.insert(uid.to_owned(), payload.clone());
					}
					payload["swap_bytes"] = json!(0);
					payload
				}
				Some("freeze") => {
					payload["writer_frozen"] = json!(true);
					payload
				}
				Some("read") => json!({"data":"MS4w"}),
				Some("terminate") => {
					if self.strict_guard_identity.load(Ordering::SeqCst) {
						let confirmed = payload["pod_uid"]
							.as_str()
							.and_then(|uid| self.admitted_guards.lock().unwrap().get(uid).cloned())
							.is_some_and(|admitted| {
								[
									"pod_uid",
									"container_name",
									"container_id",
									"area_id",
									"epoch",
									"image",
								]
								.iter()
								.all(|k| admitted[k] == payload[k])
							});
						json!({"termination_confirmed": confirmed})
					} else {
						json!({"termination_confirmed":true})
					}
				}
				_ => json!({}),
			}
		} else if r.command.get(1).is_some_and(|s| s == "claim-task") {
			self.bindings
				.lock()
				.unwrap()
				.insert(r.pod, serde_json::from_str(&r.command[2]).unwrap());
			json!({})
		} else if r.command.get(1).is_some_and(|s| s == "rebind-task") {
			let mut bindings = self.bindings.lock().unwrap();
			if bindings.get(&r.pod) != Some(&serde_json::from_str::<Value>(&r.command[2]).unwrap())
			{
				return failed();
			}
			bindings.insert(r.pod, serde_json::from_str(&r.command[3]).unwrap());
			json!({})
		} else if r.command.get(1).is_some_and(|s| s == "terminate-all") {
			if let Some(bytes) = self.termination.lock().unwrap().clone() {
				return output(bytes);
			}
			let mut proofs = self.proofs.lock().unwrap();
			let terminated = proofs.len();
			proofs.clear();
			self.port_busy.store(false, Ordering::SeqCst);
			json!({"terminated":terminated, "confirmed":true})
		} else if r.command.get(1).is_some_and(|s| s == "delegated-ready") {
			let id = &r.command[2];
			let ready = self.proofs.lock().unwrap().contains_key(id);
			json!({"ready": ready})
		} else if r.command.get(1).is_some_and(|s| s == "finish-delegated") {
			let id = &r.command[2];
			let code: i32 = r.command[4].parse().unwrap();
			let mut proofs = self.proofs.lock().unwrap();
			let already_ended = proofs
				.get_mut(id)
				.is_some_and(|proof| std::mem::replace(&mut proof.2, true));
			if !already_ended {
				self.ends
					.lock()
					.unwrap()
					.insert(id.clone(), json!({"status":"completed","exit_code":code}));
			}
			json!({"ok": true})
		} else if r.command.get(1).is_some_and(|s| s == "supervise") {
			if r.command[3] == "background" {
				self.port_busy.store(true, Ordering::SeqCst);
			}
			let key = std::str::from_utf8(&r.input)
				.unwrap()
				.lines()
				.next()
				.unwrap();
			self.proofs.lock().unwrap().insert(
				r.command[4].clone(),
				(r.command[5].clone(), key.into(), false),
			);
			json!({"status":"running"})
		} else if r.command.len() == 2 && r.command[1] == "ready" {
			if self.not_ready.load(Ordering::SeqCst) {
				return failed();
			}
			json!({})
		} else if r.command.get(1).is_some_and(|s| s == "room") {
			let (threads, limit) = self.sampled_threads.lock().unwrap().unwrap_or((5, 128));
			json!({"pod_uid":r.command[2],"memory_bytes":4096,"memory_limit":2147483648_u64,"threads":threads,"process_limit":limit})
		} else if r.command.get(1).is_some_and(|s| s == "probe")
			&& r.command.last().is_some_and(|kind| kind == "packages")
		{
			self.package_report
				.lock()
				.unwrap()
				.clone()
				.unwrap_or_else(|| json!({"installed":true,"user_created":true,"user_switch":true}))
		} else if r.command.get(1).is_some_and(|s| s == "probe") {
			let n = self.guest_limit.lock().unwrap().unwrap_or(128);
			if r.command.last().is_some_and(|arg| arg == "user-fork")
				&& self.lose_fork_reply.swap(false, Ordering::SeqCst)
			{
				let mut lost = output(vec![]);
				lost.outcome = Outcome::Unknown("containerManager.WaitPID: EOF".into());
				return lost;
			}
			let leaked = self.leak_fork_limit.load(Ordering::SeqCst)
				&& self
					.commands
					.lock()
					.unwrap()
					.iter()
					.any(|cmd| cmd.last().is_some_and(|arg| arg == "user-fork"));
			let ceiling = if !leaked && r.command.last().unwrap() == "user" {
				n
			} else {
				n.min(64)
			};
			json!({"uid":0,"kernel":"gVisor","no_new_privs":1,"caps":{"CapInh":0,"CapPrm":0,"CapEff":192,"CapBnd":192,"CapAmb":0},"process_limit":[ceiling,ceiling],"process_limit_locked":true,"process_limit_unraiseable":true,"fork_denied":ceiling <= 64,"raw_socket":false,"system_absent":true,"user_namespace_blocked":true,"proc_root_blocked":true,"control_environ_blocked":!self.control_readable.load(Ordering::SeqCst),"service_account_absent":true,"root_writable":true,"helpers_read_only":true})
		} else if cmd.contains("probe.py") {
			json!({"protocol":"aidash-admission-probe/2","kernel":"gVisor","python":"3.12.0","uid":10000,"process_limit":128,"physical_page_size":4096,"service_account_absent":true,"host_sockets_absent":true,"root_read_only":true,"egress_denied":{"1.1.1.1":!self.fail_probe.load(Ordering::SeqCst),"169.254.169.254":true},"environment":[],"disk_enforced":{"/work":true,"/tmp":true},"guest_capacity_target":112,"guest_capacity_verified":112,"fork_probe_limit":8,"fork_denied":true,"fork_error":"EAGAIN","children_before_limit":7,"base_packages":{"ipykernel":"1","numpy":"1","pandas":"1","matplotlib":"1","openpyxl":"1","pypdf":"1"}})
		} else if cmd.contains("/opt/aidash/aidash-sandbox-tools render 1 ") {
			json!({"state":"unsupported"})
		} else if cmd.contains("extract.py") {
			let hold = self.hold_document.lock().unwrap().clone();
			if let Some(hold) = hold {
				hold.pass().await;
			}
			let failure = *self.document_failure.lock().unwrap();
			if let Some(failure) = failure {
				return failure();
			}
			json!({"state":"ready","units":1,"output":"extracted.txt"})
		} else if cmd.contains("image-status") {
			pass(&self.image_status).await;
			json!({"image_changed":false})
		} else if !cmd.contains("aidash-acp") && r.command.get(1).is_some_and(|s| s == "files") {
			let op = cmd
				.split_once(" files ")
				.unwrap()
				.1
				.split_whitespace()
				.next()
				.unwrap();
			if op == "patch" {
				pass(&self.patch_exec).await;
			}
			let fenced = {
				let mut wiped = self.wiped_clears.lock().unwrap();
				let entry = wiped.entry(r.pod.clone()).or_insert(0);
				if op == "wipe_thread" {
					assert!(payload["ticket"].is_string());
				}
				if matches!(op, "clear_thread" | "wipe_thread") {
					let counted = payload["clears"].as_u64();
					*entry = (*entry).max(counted.expect("a wipe carries its count"));
				}
				op == "patch" && *entry > payload["clears"].as_u64().unwrap_or(0)
			};
			let result = match op {
				"write" => json!({"size":2}),
				"read" => json!({"data":"AP8=","size":2,"next_offset":2,"eof":true}),
				"patch" => json!({"changed":["a"]}),
				"manifest" => {
					json!({"files":[{"path":"a","size":7,"sha256":"d29210777777dac0b3d12f6a656a073c9ba717cf6932dbc01b0cc6dc1e7779b8"},{"path":"bin","size":2,"sha256":"06eb7d6a69ee19e5fbdf749018d3d2abfa04bcbd1365db312eb86dc7169389b8"}],"skipped_symlinks":[],"truncated":false})
				}
				"search" => {
					json!({"matches":[{"path":"a","line":1,"text":"needle"}],"truncated":false})
				}
				"usage" => json!({"bytes":2048,"root_bytes":321}),
				"clear_thread" | "wipe_thread" => json!({"cleared":true}),
				_ => panic!("unexpected file operation {op}"),
			};
			if fenced {
				json!({"error":{"code":"layer_gone"}})
			} else {
				json!({"result":result})
			}
		} else if cmd.contains("port-check") {
			json!({"ready":self.port_busy.load(Ordering::SeqCst)})
		} else if cmd.contains("/opt/aidash/aidash-sandbox-tools browser ctl ") {
			json!({"state":"ready","display":":1","content":[],"is_error":false,"storage_state":{"cookies":[],"origins":[]}})
		} else if cmd.contains(" mcp ") {
			json!({"ready":true,"message":{"jsonrpc":"2.0","id":1,"result":{}}})
		} else if r.command.get(1).is_some_and(|v| v == "manifest") {
			if self.fail_helper_manifest.load(Ordering::SeqCst) {
				return failed();
			}
			if let Some(replacement) = self.replace_on_helper_manifest.lock().unwrap().take() {
				let mut pods = self.pods.lock().unwrap();
				if let Some(pod) = pods.get_mut(&r.pod) {
					pod.metadata.uid = Some(replacement);
				}
			}
			self.helper_manifest
				.lock()
				.unwrap()
				.clone()
				.unwrap_or_else(|| json!({"protocol_version":"2.1.0","capabilities":["acp-control","bootstrap","checkpoint","files","guest-exec","mcp_session","network-canary","packages","scratch-archive","scratch-fingerprint","scratch-restore","prepare","probe","rebind-task","terminate-all","stop","stop-command","supervise"]}))
		} else if cmd.contains("prune-layer") {
			json!(true)
		} else if cmd.contains("usage-layer") {
			json!({"bytes":4096})
		} else if cmd.contains("aidash-acp") {
			json!({"status":"stopped","reason":"cancelled"})
		} else if r
			.command
			.get(1)
			.is_some_and(|s| s == "stop" || s == "stop-command")
		{
			let id = &r.command[2];
			let left = format!("{id}.left");
			// A command that cannot be stopped keeps its supervisor.
			let stuck = self.fail_stop_for.lock().unwrap().as_ref() == Some(id);
			let lost = self.lose_stop_for.lock().unwrap().as_ref() == Some(id);
			let leaves = self.leaves_processes.lock().unwrap().as_ref() == Some(id);
			let mut proofs = self.proofs.lock().unwrap();
			if lost && !leaves {
				return failed();
			}
			let ended = proofs
				.get_mut(id)
				.is_some_and(|proof| std::mem::replace(&mut proof.2, true));
			// Processes a script left behind are supervised under its own key.
			let parent = id
				.strip_suffix(".left")
				.filter(|parent| self.ends.lock().unwrap().contains_key(*parent))
				.and_then(|parent| proofs.get(parent).cloned());
			if let Some((run, key, _)) = parent {
				proofs.insert(id.clone(), (run, key, true));
			}
			if leaves && !ended {
				let (run, key, _) = proofs[id].clone();
				proofs.insert(left.clone(), (run, key, false));
			}
			if lost {
				return failed();
			}
			// Both share one supervisor, which a `stop` ends with all it watches.
			if r.command[1] == "stop"
				&& let Some(left) = proofs.get_mut(&left)
			{
				left.2 = true;
			} else if ended && !stuck {
				return failed();
			}
			json!({"status":"stopped"})
		} else if r.command.get(1).is_some_and(|s| s == "result") {
			let id = &r.command[2];
			let held = self
				.hold_result_of
				.lock()
				.unwrap()
				.take_if(|(held, _)| held == id);
			if let Some((_, hold)) = held {
				hold.pass().await;
			}
			if self.fail_result_for.lock().unwrap().as_ref() == Some(id) {
				return failed();
			}
			let ended = {
				let ends = self.ends.lock().unwrap();
				let proofs = self.proofs.lock().unwrap();
				ends.get(id)
					.zip(proofs.get(id))
					.map(|(end, (run, key, _))| self.signed(id, run, key, end))
			};
			if let Some(ended) = ended {
				ended
			} else if let Some((run, key, true)) = self.proofs.lock().unwrap().get(id) {
				if self.hang_after_result_of.lock().unwrap().as_ref() == Some(id) {
					self.pod_reads_hang.store(true, Ordering::SeqCst);
				}
				let mut result = if self.fail_stop_for.lock().unwrap().as_ref() == Some(id) {
					json!({"protocol_version":"2.1.0","operation_id":id,"run_id":run,"status":"termination_unconfirmed"})
				} else if self.leaves_processes.lock().unwrap().as_ref() == Some(id) {
					json!({"protocol_version":"2.1.0","operation_id":id,"run_id":run,"status":"completed","stdout":"","stderr":"","exit_code":0,"truncated":false,"left_running":format!("{id}.left")})
				} else if let Some(code) = self.completed_exit_codes.lock().unwrap().get(id) {
					json!({"protocol_version":"2.1.0","operation_id":id,"run_id":run,"status":"completed","stdout":"b2sK","stderr":"","exit_code":code,"truncated":false})
				} else {
					json!({"protocol_version":"2.1.0","operation_id":id,"run_id":run,"status":"stopped","stdout":"c2F2ZWQ=","stderr":"","exit_code":143,"truncated":false})
				};
				result["auth"] = json!(aidash_runner_proof::sign_receipt(&result, key.as_bytes()));
				result
			} else {
				// The helper found no saved result.
				Value::Null
			}
		} else if let [_, op, id, stream, offset, limit] = r.command.as_slice()
			&& op == "output"
			&& stream == "stdout"
			&& let Some(printed) = self.printed.lock().unwrap().get(id)
		{
			let from = offset.parse::<usize>().unwrap();
			let next = (from + limit.parse::<usize>().unwrap()).min(printed.len());
			json!({"data":STANDARD.encode(&printed[from..next]),"next_offset":next,"size":printed.len(),"eof":next==printed.len()})
		} else if cmd.contains("lines=[json.loads") {
			let hold = self.hold_journal.lock().unwrap().clone();
			if let Some(hold) = hold {
				hold.pass().await;
			}
			return output(b"1\n".to_vec());
		} else {
			json!({})
		};
		output(serde_json::to_vec(&result).unwrap())
	}
	async fn exec_output(&self, mut r: Exec, stdout: mpsc::Sender<Bytes>) -> Execution {
		self.commands.lock().unwrap().push(r.command.clone());
		// Only a reader Pod checks its own binding.
		assert!(unfence(&mut r.command) || r.container == "reader");
		let pod = self.pod(&r.pod).expect("exec in a Pod that is not there");
		let containers = pod.spec.unwrap().containers;
		assert!(containers.iter().any(|c| c.name == r.container));
		if r.command[1] == "scratch-archive" {
			let mut done = self.scratch_helper(r).await;
			let mut frame = std::mem::take(&mut done.stdout.data);
			if let Some(at) = *self.break_copy.lock().unwrap() {
				frame.truncate(at);
			}
			// Split both the JSON line and the binary payload.
			let split = frame.len().min(89);
			for chunk in frame[..split]
				.chunks(89)
				.chain(frame[split..].chunks(64 << 10))
			{
				if stdout.send(Bytes::copy_from_slice(chunk)).await.is_err() {
					break;
				}
			}
			pass(&self.scratch_finished).await;
			if let Some(detail) = self.scratch_refusal.lock().unwrap().take() {
				done = failed();
				done.stderr.data = serde_json::to_vec(&detail).unwrap();
			}
			return done;
		}
		assert_eq!(r.command[1], "checkpoint");
		let mut layer = self.layer.lock().unwrap().clone().unwrap_or_else(archive);
		let broken = *self.break_copy.lock().unwrap();
		if let Some(at) = broken {
			layer.truncate(at);
		}
		let hold = self.hold_copy.lock().unwrap().clone();
		for (at, chunk) in layer.chunks(64 << 10).enumerate() {
			if at == 1
				&& let Some(gate) = &hold
			{
				gate.notified().await;
			}
			if stdout.send(Bytes::copy_from_slice(chunk)).await.is_err() {
				break;
			}
		}
		let mut done = output(vec![]);
		if broken.is_some() || stdout.is_closed() {
			done.outcome = Outcome::Unknown("connection lost".into());
		}
		done
	}
	async fn exec_duplex(
		&self,
		r: Exec,
		input: Box<dyn tokio::io::AsyncRead + Send + Unpin>,
		stdout: mpsc::Sender<Bytes>,
	) -> Execution {
		use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
		assert!(
			r.command
				.ends_with(&["node-cache".into(), "space-stream".into()])
		);
		self.commands.lock().unwrap().push(r.command);
		let mut reader = BufReader::new(input);
		let mut header = String::new();
		reader.read_line(&mut header).await.unwrap();
		let request: Value = serde_json::from_str(&header).unwrap();
		let mut manifest = vec![0; request["manifest_bytes"].as_u64().unwrap() as usize];
		reader.read_exact(&mut manifest).await.unwrap();
		use sha2::{Digest, Sha256};
		assert_eq!(request["version"], hex::encode(Sha256::digest(&manifest)));
		let decision = self.cache_decision.lock().unwrap().clone();
		if !decision.is_empty() {
			for chunk in decision.as_bytes().chunks(2) {
				if stdout.send(Bytes::copy_from_slice(chunk)).await.is_err() {
					break;
				}
			}
		}
		drop(stdout);
		let mut body = Vec::new();
		reader.read_to_end(&mut body).await.unwrap();
		*self.cache_body.lock().unwrap() = Some(body);
		output(vec![])
	}
	async fn exec_interactive(
		&self,
		r: Exec,
		on_line: Arc<dyn Fn(Vec<u8>) -> bool + Send + Sync>,
		mut answers: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
	) -> Execution {
		let last_words = self.acp_dies_after.lock().unwrap().clone();
		if let Some(printed) = last_words {
			self.commands.lock().unwrap().push(r.command.clone());
			let mut stdout = Output::default();
			for line in printed.split_inclusive(|&b| b == b'\n') {
				if on_line(line.to_vec()) {
					stdout.data.extend_from_slice(line);
				}
			}
			if self.acp_hangs.load(Ordering::SeqCst) {
				std::future::pending::<()>().await;
			}
			return Execution {
				stdout,
				stderr: Output::default(),
				outcome: Outcome::Remote(Box::new(
					serde_json::from_value(json!({"status":"Failure","reason":"NonZeroExitCode",
						"details":{"causes":[{"reason":"ExitCode","message":"137"}]}}))
					.unwrap(),
				)),
			};
		}
		if !self.interactive_permission.load(Ordering::SeqCst) {
			return self.exec(r).await;
		}
		self.commands.lock().unwrap().push(r.command.clone());
		let perm = b"{\"permission_request\":{\"id\":\"perm-1\",\"kind\":\"exec\",\"title\":\"Run test\",\"locations\":[\"/work/a\"],\"wait_seconds\":30}}\n".to_vec();
		on_line(perm.clone());
		let answer = tokio::time::timeout(Duration::from_secs(5), answers.recv())
			.await
			.ok()
			.flatten();
		let mut stdout = perm;
		if let Some(ans) = answer {
			let text = String::from_utf8_lossy(&ans).trim().to_owned();
			self.received_permission_answers.lock().unwrap().push(text);
			stdout.extend_from_slice(b"{\"status\":\"stopped\",\"reason\":\"end_turn\"}\n");
		} else {
			stdout.extend_from_slice(b"{\"status\":\"failed\",\"reason\":\"timeout\"}\n");
		}
		output(stdout)
	}
}
fn storage_class(claim: &PersistentVolumeClaim) -> Option<&str> {
	claim.spec.as_ref()?.storage_class_name.as_deref()
}
pub fn failed() -> Execution {
	Execution {
		stdout: Output::default(),
		stderr: Output::default(),
		outcome: Outcome::Remote(Box::new(Status {
			status: Some("Failure".into()),
			..Default::default()
		})),
	}
}
impl Cluster {
	/// Run the workspace helper against a disposable guest tree. Translate
	/// only the mount path, leaving the command, flags and bytes intact.
	async fn scratch_helper(&self, r: Exec) -> Execution {
		use std::process::Stdio;
		use tokio::io::AsyncWriteExt;
		assert_eq!(r.container, "execution");
		assert_eq!(r.command[0], "/opt/aidash/aidash-pod-helper");
		let root = self.scratch_root.lock().unwrap().clone().unwrap();
		let mount = match r.command[2].as_str() {
			"/scratch-system/image-root/rootfs/work" => root.join("work"),
			"/scratch-system/image-root/rootfs" => root,
			other => panic!("unexpected mount {other}"),
		};
		let helper = std::path::Path::new(env!("CARGO_BIN_EXE_aidash-runner"))
			.with_file_name("aidash-pod-helper");
		let mut child = tokio::process::Command::new(helper)
			.arg(&r.command[1])
			.arg(mount)
			.args(&r.command[3..])
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.spawn()
			.expect("build aidash-pod-helper with the Runner workspace");
		child
			.stdin
			.take()
			.unwrap()
			.write_all(&r.input)
			.await
			.unwrap();
		let result = child.wait_with_output().await.unwrap();
		if result.status.success() {
			output(result.stdout)
		} else {
			let mut done = failed();
			done.stderr.data = result.stderr;
			done
		}
	}
}

fn output(data: Vec<u8>) -> Execution {
	Execution {
		stdout: Output {
			data,
			truncated: false,
		},
		stderr: Output::default(),
		outcome: Outcome::Remote(Box::new(Status {
			status: Some("Success".into()),
			..Default::default()
		})),
	}
}
fn archive() -> Vec<u8> {
	archive_of(&[])
}
/// A tar archive of one regular file.
pub fn archive_of(content: &[u8]) -> Vec<u8> {
	let mut archive = tar::Builder::new(Vec::new());
	let mut header = tar::Header::new_ustar();
	header.set_size(content.len() as u64);
	header.set_mode(0o644);
	header.set_uid(0);
	header.set_gid(0);
	header.set_mtime(0);
	archive.append_data(&mut header, "a", content).unwrap();
	archive.into_inner().unwrap()
}
