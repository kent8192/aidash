use aidash_runner::kube_transport::*;
use anyhow::Result;
use k8s_openapi::{
	DeepMerge,
	api::{
		core::v1::{PersistentVolume, PersistentVolumeClaim, Pod},
		networking::v1::NetworkPolicy,
	},
	apimachinery::pkg::apis::meta::v1::Status,
};
use kube::ResourceExt;
use serde_json::{Value, json};
use std::{
	collections::{HashMap, HashSet},
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

/// The first signal reports that a call arrived; the second lets it continue.
pub type Barrier = Arc<Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>>;
async fn hold(barrier: &Barrier) {
	let gate = barrier.lock().unwrap().take();
	if let Some((arrived, release)) = gate {
		arrived.notify_one();
		release.notified().await;
	}
}
type Proofs = Arc<Mutex<HashMap<String, (String, String, bool)>>>;
#[derive(Clone, Default)]
pub struct Cluster {
	proofs: Proofs,
	pods: Arc<Mutex<HashMap<String, Pod>>>,
	claims: Arc<Mutex<HashMap<String, PersistentVolumeClaim>>>,
	pub fail_probe: Arc<AtomicBool>,
	pub fail_image_probe: Arc<AtomicBool>,
	pub fail_stop_for: Arc<Mutex<Option<String>>>,
	/// The helper refuses to stop this command, which keeps running.
	pub refuse_stop_of: Arc<Mutex<Option<String>>>,
	/// This command completed and left a process running. The Runner learns it
	/// only after its stop was refused.
	pub leaves_running: Arc<Mutex<Option<String>>>,
	/// The helper gives no answer about the result of this command.
	pub lose_result_of: Arc<Mutex<Option<String>>>,
	/// The helper cannot read the result of this command.
	pub fail_result_for: Arc<Mutex<Option<String>>>,
	pub fail_isolated_retire: Arc<AtomicBool>,
	pub block_doc_exec: Arc<Mutex<Option<Arc<tokio::sync::Notify>>>>,
	pub block_journal_exec: Arc<Mutex<Option<Arc<tokio::sync::Notify>>>>,
	pub image_status_barrier: Barrier,
	pub delayed_claim_deletes: Arc<Mutex<HashMap<String, usize>>>,
	pub interactive_permission: Arc<AtomicBool>,
	pub received_permission_answers: Arc<Mutex<Vec<String>>>,
	pub incompatible_peer: Option<&'static str>,
	pub commands: Arc<Mutex<Vec<Vec<String>>>>,
	/// How long each command run by `exec` may take, in the order they ran.
	pub deadlines: Arc<Mutex<Vec<Duration>>>,
	pub guard_requests: Arc<Mutex<Vec<Value>>>,
	/// The helper answers `ready` with a failure.
	pub not_ready: Arc<AtomicBool>,
	/// The next Pod patch returns a Pod whose deletion has started.
	pub delete_on_patch: Arc<AtomicBool>,
	/// The next Pod deletion leaves a Pod of the same name with this UID.
	pub replace_on_delete: Arc<Mutex<Option<String>>>,
	/// Claim reads never answer once a claim deletion was accepted.
	pub hang_after_claim_delete: Arc<AtomicBool>,
	claim_reads_hang: Arc<AtomicBool>,
	/// Hold the next claim deletion.
	pub claim_delete_barrier: Barrier,
	/// Hold a claim read once `claim_reads_before_barrier` more were answered.
	pub claim_read_barrier: Barrier,
	pub claim_reads_before_barrier: Arc<Mutex<usize>>,
	pub fail_reader_delete: Arc<AtomicBool>,
	pub retain_volumes: Arc<AtomicBool>,
	/// Hold the next archive stream open: the first signal reports its start.
	pub stream_barrier: Barrier,
	/// The next archive stream is larger than any socket buffer and ends with
	/// its deadline when the client does not read it.
	pub endless_stream: Arc<AtomicBool>,
	/// Hold the creation of the next Layer reader Pod.
	pub reader_barrier: Barrier,
	/// Hold the next Pod deletion.
	pub pod_delete_barrier: Barrier,
	/// The next Pod creation finds this volume replaced by another one.
	pub replace_claim_on_create: Arc<Mutex<Option<String>>>,
	/// New Pods wait in their `helpers` init container until the guard lets them go.
	pub init_phase: Arc<AtomicBool>,
	port_busy: Arc<AtomicBool>,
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
	/// Every created Pod and claim, in order.
	pub created: Arc<Mutex<Vec<Value>>>,
}
impl Cluster {
	pub fn has_pod(&self, name: &str) -> bool {
		self.pods.lock().unwrap().contains_key(name)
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
	/// Complete a command that leaves a process running.
	pub fn leave_process(&self, id: &str) {
		*self.leaves_running.lock().unwrap() = Some(id.to_owned());
		let mut proofs = self.proofs.lock().unwrap();
		let (run, key, _) = proofs[id].clone();
		proofs.insert(format!("{id}.left"), (run.clone(), key.clone(), false));
		proofs.insert(id.to_owned(), (run, key, true));
	}
	/// End a command as its supervisor does: the result is saved, and nothing is
	/// left to stop.
	pub fn end_command(&self, id: &str) {
		self.proofs.lock().unwrap().get_mut(id).unwrap().2 = true;
	}
	pub fn pending(&self, name: &str) {
		let mut claims = self.claims.lock().unwrap();
		let claim = claims.get_mut(name).unwrap();
		claim.status.get_or_insert_default().phase = Some("Pending".into());
		claim.spec.get_or_insert_default().volume_name = None;
	}
	pub fn bind_claims(&self) {
		for claim in self.claims.lock().unwrap().values_mut() {
			claim.status.get_or_insert_default().phase = Some("Bound".into());
			claim.spec.get_or_insert_default().volume_name = claim.metadata.uid.clone();
		}
	}
	pub fn evict(&self, name: &str) {
		self.bind_claims();
		self.pods.lock().unwrap().remove(name).unwrap();
	}
	pub fn claim_uid(&self, name: &str) -> String {
		self.claims.lock().unwrap()[name]
			.metadata
			.uid
			.clone()
			.unwrap()
	}
	pub fn has_claim(&self, name: &str) -> bool {
		self.claims.lock().unwrap().contains_key(name)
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
	pub fn label_claim(&self, name: &str, key: &str, value: &str) {
		self.claims
			.lock()
			.unwrap()
			.get_mut(name)
			.unwrap()
			.metadata
			.labels
			.get_or_insert_default()
			.insert(key.into(), value.into());
	}
	pub fn mark_deleting(&self, name: &str) {
		let mut pods = self.pods.lock().unwrap();
		let pod = pods.get_mut(name).unwrap();
		pod.metadata.deletion_timestamp =
			Some(serde_json::from_value(json!("2026-01-01T00:00:00Z")).unwrap());
	}
}
fn mounts(pod: &Pod) -> Vec<String> {
	pod.spec
		.iter()
		.flat_map(|s| s.volumes.iter().flatten())
		.filter_map(|v| Some(v.persistent_volume_claim.as_ref()?.claim_name.clone()))
		.collect()
}
fn ready(mut pod: Pod) -> Pod {
	pod.metadata.uid = Some("00000000-0000-0000-0000-000000000012".into());
	pod.metadata.resource_version = Some("1".into());
	pod.spec.get_or_insert_default().node_name = Some("test".into());
	pod.status=Some(serde_json::from_value(json!({"phase":"Running","podIP":"10.0.0.1","conditions":[{"type":"Ready","status":"True"}],"containerStatuses":[{"containerID":format!("containerd://{}","a".repeat(64)),"name":"execution","ready":true,"restartCount":0,"image":"runner","imageID":"runner","state":{"running":{}}}]})).unwrap());
	pod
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
		let mut p = ready(pod.clone());
		if p.name_any().starts_with("layer-read-") {
			hold(&self.reader_barrier).await;
		}
		let replaced = self.replace_claim_on_create.lock().unwrap().take();
		if let Some(claim) = replaced {
			self.recreate_claim(&claim);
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
		if p.name_any().starts_with("acp-snap-")
			&& let Some(st) = p.status.as_mut()
		{
			st.phase = Some("Succeeded".into());
		}
		self.created
			.lock()
			.unwrap()
			.push(serde_json::to_value(pod)?);
		self.mounted.lock().unwrap().extend(mounts(pod));
		if self.init_phase.load(Ordering::SeqCst)
			&& p.spec.as_ref().is_some_and(|s| s.init_containers.is_some())
		{
			p = initializing(p);
		}
		let mut pods = self.pods.lock().unwrap();
		anyhow::ensure!(!pods.contains_key(&p.name_any()));
		pods.insert(p.name_any(), p.clone());
		Ok(p)
	}
	async fn get(&self, name: &str) -> Result<Option<Pod>> {
		let mut pod = self.pods.lock().unwrap().get(name).cloned();
		if let Some(p) = pod.as_mut() {
			let used = mounts(p);
			let claims: Vec<_> = {
				let claims = self.claims.lock().unwrap();
				used.iter().filter_map(|c| claims.get(c)).cloned().collect()
			};
			if claims.iter().any(|c| self.unbound(c)) {
				p.status = Some(Default::default());
			}
		}
		Ok(pod)
	}
	async fn list(&self, labels: &str) -> Result<Vec<Pod>> {
		if labels.contains("guard") {
			return Ok(vec![ready(serde_json::from_value(
				json!({"metadata":{"name":"guard"}}),
			)?)]);
		}
		Ok(self
			.pods
			.lock()
			.unwrap()
			.values()
			.filter(|p| {
				labels.split(',').all(|term| match term.split_once('=') {
					Some((k, v)) => p.labels().get(k).is_some_and(|val| val == v),
					None => term.is_empty() || p.labels().contains_key(term),
				})
			})
			.cloned()
			.collect())
	}
	async fn delete(&self, name: &str, uid: &str, _: Duration) -> Result<()> {
		if name.starts_with("operation-") && self.fail_isolated_retire.load(Ordering::SeqCst) {
			anyhow::bail!("simulated retirement failure");
		}
		if name.starts_with("layer-read-") && self.fail_reader_delete.load(Ordering::SeqCst) {
			anyhow::bail!("simulated reader deletion failure");
		}
		hold(&self.pod_delete_barrier).await;
		let mut pods = self.pods.lock().unwrap();
		if let Some(p) = pods.get(name) {
			anyhow::ensure!(p.metadata.uid.as_deref() == Some(uid));
		}
		if let Some(mut pod) = pods.remove(name)
			&& let Some(successor) = self.replace_on_delete.lock().unwrap().take()
		{
			pod.metadata.uid = Some(successor);
			pods.insert(name.into(), pod);
		}
		Ok(())
	}
	async fn patch(&self, name: &str, patch: Value) -> Result<Pod> {
		let mut pods = self.pods.lock().unwrap();
		let pod = pods.get_mut(name).unwrap();
		pod.merge_from(serde_json::from_value(patch)?);
		if self.delete_on_patch.swap(false, Ordering::SeqCst) {
			pod.metadata.deletion_timestamp =
				Some(serde_json::from_value(json!("2026-01-01T00:00:00Z")).unwrap());
		}
		Ok(pod.clone())
	}
	async fn resize(&self, name: &str, patch: Value) -> Result<Pod> {
		self.patch(name, patch).await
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
		Ok(Some(serde_json::from_value(
			json!({"metadata":{"name":name},"spec":{"persistentVolumeReclaimPolicy":policy,"storageClassName":"csi","csi":{"driver":"pd.csi.storage.gke.io","volumeHandle":name},"claimRef":{"name":pvc.metadata.name,"uid":pvc.metadata.uid,"namespace":"sandbox"}}}),
		)?))
	}
	async fn get_claim(&self, name: &str) -> Result<Option<PersistentVolumeClaim>> {
		if self.claim_reads_hang.load(Ordering::SeqCst) {
			std::future::pending::<()>().await;
		}
		let early = {
			let mut left = self.claim_reads_before_barrier.lock().unwrap();
			let early = *left > 0;
			*left = left.saturating_sub(1);
			early
		};
		if !early {
			hold(&self.claim_read_barrier).await;
		}
		let mut delayed = self.delayed_claim_deletes.lock().unwrap();
		if let Some(remaining) = delayed.get_mut(name) {
			if *remaining == 0 {
				delayed.remove(name);
				self.claims.lock().unwrap().remove(name);
			} else if *remaining < usize::MAX {
				*remaining -= 1;
			}
		}
		drop(delayed);
		let mut claim = self.claims.lock().unwrap().get(name).cloned();
		if let Some(c) = claim.as_mut()
			&& self.unbound(c)
		{
			c.status.get_or_insert_default().phase = Some("Pending".into());
		}
		Ok(claim)
	}
	async fn list_claims(&self, _: &str) -> Result<Vec<PersistentVolumeClaim>> {
		Ok(self.claims.lock().unwrap().values().cloned().collect())
	}
	async fn create_claim(&self, p: &PersistentVolumeClaim) -> Result<PersistentVolumeClaim> {
		self.created.lock().unwrap().push(serde_json::to_value(p)?);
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
			claim
				.status
				.get_or_insert_default()
				.capacity
				.get_or_insert_default()
				.insert("storage".into(), qty);
		}
		Ok(claim.clone())
	}
	async fn get_storage_class(&self, name: &str) -> Result<Option<Value>> {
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
		Ok(vec![json!({
			"storageClassName": "csi",
			"capacity": "10Gi",
		})])
	}
	async fn list_nodes(&self) -> Result<Vec<Value>> {
		Ok(vec![
			json!({"metadata": {"name": "test", "labels": {"kubernetes.io/hostname": "test"}}}),
		])
	}
	async fn delete_claim(&self, name: &str, uid: &str) -> Result<()> {
		hold(&self.claim_delete_barrier).await;
		if self.hang_after_claim_delete.load(Ordering::SeqCst) {
			self.claim_reads_hang.store(true, Ordering::SeqCst);
			return Ok(());
		}
		let mut claims = self.claims.lock().unwrap();
		if let Some(p) = claims.get_mut(name) {
			anyhow::ensure!(p.metadata.uid.as_deref() == Some(uid));
			if self
				.delayed_claim_deletes
				.lock()
				.unwrap()
				.contains_key(name)
			{
				p.metadata.deletion_timestamp =
					Some(serde_json::from_value(json!("2026-01-01T00:00:00Z")).unwrap());
				return Ok(());
			}
		}
		claims.remove(name);
		Ok(())
	}
	async fn apply_policy(&self, _: &NetworkPolicy) -> Result<()> {
		Ok(())
	}
	async fn exec(&self, mut r: Exec) -> Execution {
		self.commands.lock().unwrap().push(r.command.clone());
		self.deadlines.lock().unwrap().push(r.deadline);
		if r.command.get(1).is_some_and(|s| s == "fenced-exec") {
			let binding: Value = serde_json::from_str(&r.command[2]).unwrap();
			assert!(binding["pod_generation"].as_u64().unwrap() > 0);
			assert!(
				r.command[3].parse::<u64>().unwrap()
					> std::time::SystemTime::now()
						.duration_since(std::time::UNIX_EPOCH)
						.unwrap()
						.as_secs()
			);
			r.command.drain(..4);
		}
		let cmd = r.command.join(" ");
		let mut payload = serde_json::from_slice::<Value>(&r.input).unwrap_or(Value::Null);
		let result = if self
			.incompatible_peer
			.is_some_and(|peer| cmd.ends_with("--capabilities") && cmd.contains(peer))
		{
			json!({"protocol_version":"99.0.0","capabilities":[]})
		} else if cmd == "/usr/local/bin/aidash-acp --capabilities" {
			json!({"protocol_version":"1.0.0","capabilities":["account_sign_in","job_files","acp_process"]})
		} else if cmd == "/usr/local/bin/aidash-acp files manifest"
			&& let Some(files) = self.acp_files.lock().unwrap().clone()
		{
			files
		} else if cmd == "/opt/aidash/aidash-node-guard --capabilities" {
			json!({"protocol_version":"1.0.0","capabilities":["freeze","limits","read","terminate","v2_limits","v2_ready","node-cache"]})
		} else if cmd == "/opt/aidash/aidash-sandbox-tools --capabilities" {
			json!({"protocol_version":"1.0.0","capabilities":["browser","render","overlay"]})
		} else if cmd.contains("node-guard") {
			self.guard_requests.lock().unwrap().push(payload.clone());
			match payload["action"].as_str() {
				Some("v2_limits") => json!({"host_tasks":448,"guest_processes":128,"swap_bytes":0}),
				Some("v2_ready") => {
					let mut pods = self.pods.lock().unwrap();
					if let Some(pod) = pods.get_mut(payload["pod_name"].as_str().unwrap()) {
						*pod = ready(pod.clone());
					}
					json!({"ready":true})
				}
				Some("v2_storage_usage") => {
					json!({"capacity_bytes":4294967296_u64,"used_bytes":1073741824_u64,"available_bytes":3221225472_u64})
				}
				Some("limits") => {
					payload["swap_bytes"] = json!(0);
					payload
				}
				Some("freeze") => {
					payload["writer_frozen"] = json!(true);
					payload
				}
				Some("read") => json!({"data":"MS4w"}),
				Some("terminate") => json!({"termination_confirmed":true}),
				_ => json!({}),
			}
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
			json!({"pod_uid":r.command[2],"memory_bytes":4096,"memory_limit":2147483648_u64,"threads":5,"process_limit":128})
		} else if r.command.get(1).is_some_and(|s| s == "probe") {
			json!({"uid":0,"kernel":"gVisor","no_new_privs":1,"caps":{"CapInh":0,"CapPrm":0,"CapEff":0,"CapBnd":0,"CapAmb":0},"process_limit":if r.command.last().unwrap()=="user"{[128,128]}else{[64,64]},"process_limit_locked":true,"process_limit_unraiseable":true,"fork_denied":true,"raw_socket":false,"system_absent":true,"user_namespace_blocked":true,"proc_root_blocked":true,"service_account_absent":true,"root_writable":true,"helpers_read_only":true})
		} else if cmd.contains("probe.py") {
			json!({"protocol":"aidash-admission-probe/2","kernel":"gVisor","python":"3.12.0","uid":10000,"process_limit":128,"physical_page_size":4096,"service_account_absent":true,"host_sockets_absent":true,"root_read_only":true,"egress_denied":{"1.1.1.1":!self.fail_probe.load(Ordering::SeqCst),"169.254.169.254":true},"environment":[],"disk_enforced":{"/work":true,"/tmp":true},"guest_capacity_target":112,"guest_capacity_verified":112,"fork_probe_limit":8,"fork_denied":true,"fork_error":"EAGAIN","children_before_limit":7,"base_packages":{"ipykernel":"1","numpy":"1","pandas":"1","matplotlib":"1","openpyxl":"1","pypdf":"1"}})
		} else if cmd.contains("/opt/aidash/aidash-sandbox-tools render 1 ") {
			json!({"state":"unsupported"})
		} else if cmd.contains("extract.py") {
			let gate = self.block_doc_exec.lock().unwrap().clone();
			if let Some(notify) = gate {
				notify.notified().await;
			}
			json!({"state":"ready","units":1,"output":"extracted.txt"})
		} else if cmd.contains("image-status") {
			hold(&self.image_status_barrier).await;
			json!({"image_changed":false})
		} else if !cmd.contains("aidash-acp") && r.command.get(1).is_some_and(|s| s == "files") {
			let op = cmd
				.split_once(" files ")
				.unwrap()
				.1
				.split_whitespace()
				.next()
				.unwrap();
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
				_ => panic!("unexpected file operation {op}"),
			};
			json!({"result":result})
		} else if cmd.contains("port-check") {
			json!({"ready":self.port_busy.load(Ordering::SeqCst)})
		} else if cmd.contains("/opt/aidash/aidash-sandbox-tools browser ctl ") {
			json!({"state":"ready","display":":1","content":[],"is_error":false,"storage_state":{"cookies":[],"origins":[]}})
		} else if cmd.contains(" mcp ") {
			json!({"ready":true,"message":{"jsonrpc":"2.0","id":1,"result":{}}})
		} else if r.command.get(1).is_some_and(|v| v == "manifest") {
			json!({"protocol_version":"1.0.0","capabilities":["supervise","result","stop"]})
		} else if cmd.contains("prune-layer") {
			json!(true)
		} else if cmd.contains("foldscope") {
			json!({"threads":[],"duties":[],"root":[]})
		} else if cmd.contains(" checkpoint") {
			return output(archive());
		} else if cmd.contains("aidash-acp") {
			json!({"status":"stopped","reason":"cancelled"})
		} else if r.command.get(1).is_some_and(|s| s == "stop") {
			let id = &r.command[2];
			if self.refuse_stop_of.lock().unwrap().as_deref() == Some(id.as_str()) {
				return failed();
			}
			if self.leaves_running.lock().unwrap().as_deref() == Some(id.as_str()) {
				self.leave_process(id);
				return failed();
			}
			// A command that cannot be stopped keeps its supervisor.
			let stuck = self.fail_stop_for.lock().unwrap().as_deref() == Some(id.as_str());
			if let Some(proof) = self.proofs.lock().unwrap().get_mut(id)
				&& std::mem::replace(&mut proof.2, true)
				&& !stuck
			{
				return failed();
			}
			json!({"status":"stopped"})
		} else if r.command.get(1).is_some_and(|s| s == "result") {
			let id = &r.command[2];
			if self.lose_result_of.lock().unwrap().as_deref() == Some(id.as_str()) {
				return Execution {
					outcome: Outcome::Unknown("exec deadline elapsed".into()),
					..failed()
				};
			}
			if self.fail_result_for.lock().unwrap().as_deref() == Some(id.as_str()) {
				return failed();
			}
			if let Some((run, key, true)) = self.proofs.lock().unwrap().get(id) {
				if self.fail_stop_for.lock().unwrap().as_deref() == Some(id.as_str()) {
					let mut result =
						json!({"operation_id":id,"run_id":run,"status":"termination_unconfirmed"});
					result["auth"] =
						json!(aidash_runner_proof::sign_receipt(&result, key.as_bytes()));
					result
				} else {
					let mut result = json!({"operation_id":id,"run_id":run,"status":"stopped","stdout":"c2F2ZWQ=","stderr":"","exit_code":143,"truncated":false});
					if self.leaves_running.lock().unwrap().as_deref() == Some(id.as_str()) {
						result["status"] = json!("completed");
						result["exit_code"] = json!(0);
						result["left_running"] = json!(format!("{id}.left"));
					}
					result["auth"] =
						json!(aidash_runner_proof::sign_receipt(&result, key.as_bytes()));
					result
				}
			} else {
				json!({"status":"running"})
			}
		} else if cmd.contains("lines=[json.loads") {
			let gate = self.block_journal_exec.lock().unwrap().clone();
			if let Some(notify) = gate {
				notify.notified().await;
			}
			return output(b"1\n".to_vec());
		} else {
			json!({})
		};
		output(serde_json::to_vec(&result).unwrap())
	}
	async fn exec_stdout_stream(
		&self,
		r: Exec,
		tx: tokio::sync::mpsc::Sender<std::io::Result<axum::body::Bytes>>,
	) -> Outcome {
		if self.endless_stream.swap(false, Ordering::SeqCst) {
			self.commands.lock().unwrap().push(r.command);
			for _ in 0..64 {
				let chunk = axum::body::Bytes::from(vec![0u8; 1 << 20]);
				match tokio::time::timeout(Duration::from_millis(500), tx.send(Ok(chunk))).await {
					Ok(Ok(())) => {}
					_ => return Outcome::Unknown("archive stream deadline".into()),
				}
			}
			panic!("the client read an archive that this test leaves unread");
		}
		hold(&self.stream_barrier).await;
		let result = self.exec(r).await;
		let _ = tx.send(Ok(result.stdout.data.into())).await;
		result.outcome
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
fn failed() -> Execution {
	Execution {
		stdout: Output::default(),
		stderr: Output::default(),
		outcome: Outcome::Remote(Box::new(Status {
			status: Some("Failure".into()),
			reason: Some("NonZeroExitCode".into()),
			..Default::default()
		})),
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
// Same single empty regular file as test_contract_fixtures.py.
pub fn archive() -> Vec<u8> {
	let mut archive = tar::Builder::new(Vec::new());
	let mut header = tar::Header::new_ustar();
	header.set_size(0);
	header.set_mode(0o644);
	header.set_uid(0);
	header.set_gid(0);
	header.set_mtime(0);
	archive
		.append_data(&mut header, "a", std::io::empty())
		.unwrap();
	archive.into_inner().unwrap()
}
