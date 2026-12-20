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
	collections::HashMap,
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

type Proofs = Arc<Mutex<HashMap<String, (String, String, bool)>>>;
#[derive(Clone, Default)]
pub struct Cluster {
	proofs: Proofs,
	pods: Arc<Mutex<HashMap<String, Pod>>>,
	claims: Arc<Mutex<HashMap<String, PersistentVolumeClaim>>>,
	pub fail_probe: Arc<AtomicBool>,
	pub incompatible_peer: Option<&'static str>,
	pub commands: Arc<Mutex<Vec<Vec<String>>>>,
	port_busy: Arc<AtomicBool>,
}
impl Cluster {
	pub fn pending(&self, name: &str) {
		let mut claims = self.claims.lock().unwrap();
		let claim = claims.get_mut(name).unwrap();
		claim.status.get_or_insert_default().phase = Some("Pending".into());
		claim.spec.get_or_insert_default().volume_name = None;
	}
	pub fn evict(&self, name: &str) {
		for claim in self.claims.lock().unwrap().values_mut() {
			claim.status.get_or_insert_default().phase = Some("Bound".into());
			claim.spec.get_or_insert_default().volume_name = claim.metadata.uid.clone();
		}
		self.pods.lock().unwrap().remove(name).unwrap();
	}
}
fn ready(mut pod: Pod) -> Pod {
	pod.metadata.uid = Some("00000000-0000-0000-0000-000000000012".into());
	pod.metadata.resource_version = Some("1".into());
	pod.spec.get_or_insert_default().node_name = Some("test".into());
	pod.status=Some(serde_json::from_value(json!({"phase":"Running","podIP":"10.0.0.1","conditions":[{"type":"Ready","status":"True"}],"containerStatuses":[{"containerID":format!("containerd://{}","a".repeat(64)),"name":"execution","ready":true,"restartCount":0,"image":"runner","imageID":"runner","state":{"running":{}}}]})).unwrap());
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
		let p = ready(pod.clone());
		let mut pods = self.pods.lock().unwrap();
		anyhow::ensure!(!pods.contains_key(&p.name_any()));
		pods.insert(p.name_any(), p.clone());
		Ok(p)
	}
	async fn get(&self, name: &str) -> Result<Option<Pod>> {
		Ok(self.pods.lock().unwrap().get(name).cloned())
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
				labels.split(',').all(|term| {
					term.split_once('=')
						.is_none_or(|(k, v)| p.labels().get(k).is_some_and(|val| val == v))
				})
			})
			.cloned()
			.collect())
	}
	async fn delete(&self, name: &str, uid: &str, _: Duration) -> Result<()> {
		let mut pods = self.pods.lock().unwrap();
		if let Some(p) = pods.get(name) {
			anyhow::ensure!(p.metadata.uid.as_deref() == Some(uid));
		}
		pods.remove(name);
		Ok(())
	}
	async fn patch(&self, name: &str, patch: Value) -> Result<Pod> {
		let mut pods = self.pods.lock().unwrap();
		let pod = pods.get_mut(name).unwrap();
		pod.merge_from(serde_json::from_value(patch)?);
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
		Ok(Some(serde_json::from_value(
			json!({"metadata":{"name":name},"spec":{"claimRef":{"name":pvc.metadata.name,"uid":pvc.metadata.uid,"namespace":"sandbox"}}}),
		)?))
	}
	async fn get_claim(&self, name: &str) -> Result<Option<PersistentVolumeClaim>> {
		Ok(self.claims.lock().unwrap().get(name).cloned())
	}
	async fn create_claim(&self, p: &PersistentVolumeClaim) -> Result<PersistentVolumeClaim> {
		let mut p = p.clone();
		p.metadata.uid = Some(uuid::Uuid::new_v4().to_string());
		p.spec.get_or_insert_default().volume_name = p.metadata.uid.clone();
		self.claims.lock().unwrap().insert(p.name_any(), p.clone());
		Ok(p)
	}
	async fn delete_claim(&self, name: &str, uid: &str) -> Result<()> {
		let mut claims = self.claims.lock().unwrap();
		if let Some(p) = claims.get(name) {
			anyhow::ensure!(p.metadata.uid.as_deref() == Some(uid));
		}
		claims.remove(name);
		Ok(())
	}
	async fn apply_policy(&self, _: &NetworkPolicy) -> Result<()> {
		Ok(())
	}
	async fn exec(&self, mut r: Exec) -> Execution {
		self.commands.lock().unwrap().push(r.command.clone());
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
		} else if cmd == "/opt/aidash/aidash-node-guard --capabilities" {
			json!({"protocol_version":"1.0.0","capabilities":["freeze","limits","read","terminate","v2_limits","v2_ready","node-cache"]})
		} else if cmd == "/opt/aidash/aidash-sandbox-tools --capabilities" {
			json!({"protocol_version":"1.0.0","capabilities":["browser","render","overlay"]})
		} else if cmd.contains("node-guard") {
			match payload["action"].as_str() {
				Some("v2_limits") => json!({"host_tasks":448,"guest_processes":128,"swap_bytes":0}),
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
		} else if r.command.get(1).is_some_and(|s| s == "room") {
			json!({"pod_uid":r.command[2],"memory_bytes":4096,"memory_limit":2147483648_u64,"threads":5,"process_limit":128})
		} else if r.command.get(1).is_some_and(|s| s == "probe") {
			json!({"uid":0,"kernel":"gVisor","no_new_privs":1,"caps":{"CapInh":0,"CapPrm":0,"CapEff":0,"CapBnd":0,"CapAmb":0},"process_limit":if r.command.last().unwrap()=="user"{[128,128]}else{[64,64]},"process_limit_locked":true,"process_limit_unraiseable":true,"fork_denied":true,"raw_socket":false,"system_absent":true,"user_namespace_blocked":true,"proc_root_blocked":true,"service_account_absent":true,"root_writable":true,"helpers_read_only":true})
		} else if cmd.contains("probe.py") {
			json!({"protocol":"aidash-admission-probe/2","kernel":"gVisor","python":"3.12.0","uid":10000,"process_limit":128,"physical_page_size":4096,"service_account_absent":true,"host_sockets_absent":true,"root_read_only":true,"egress_denied":{"1.1.1.1":!self.fail_probe.load(Ordering::SeqCst),"169.254.169.254":true},"environment":[],"disk_enforced":{"/work":true,"/tmp":true},"guest_capacity_target":112,"guest_capacity_verified":112,"fork_probe_limit":8,"fork_denied":true,"fork_error":"EAGAIN","children_before_limit":7,"base_packages":{"ipykernel":"1","numpy":"1","pandas":"1","matplotlib":"1","openpyxl":"1","pypdf":"1"}})
		} else if cmd.contains("/opt/aidash/aidash-sandbox-tools render 1 ") {
			json!({"state":"unsupported"})
		} else if cmd.contains("extract.py") {
			json!({"state":"ready","units":1})
		} else if cmd.contains("image-status") {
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
			if let Some(proof) = self.proofs.lock().unwrap().get_mut(&r.command[2]) {
				proof.2 = true;
			}
			json!({"status":"stopped"})
		} else if r.command.get(1).is_some_and(|s| s == "result") {
			let id = &r.command[2];
			if let Some((run, key, true)) = self.proofs.lock().unwrap().get(id) {
				let mut result = json!({"operation_id":id,"run_id":run,"status":"stopped","stdout":"","stderr":"","exit_code":143,"truncated":false});
				result["auth"] = json!(aidash_runner_protocol::canonical::sign_receipt(
					&result,
					key.as_bytes()
				));
				result
			} else {
				json!({"status":"running"})
			}
		} else if cmd.contains("request['journal']") {
			return output(b"1\n".to_vec());
		} else {
			json!({})
		};
		output(serde_json::to_vec(&result).unwrap())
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
