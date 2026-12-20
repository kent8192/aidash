//! Startup proof and lifecycle shared by the three ephemeral sandbox profiles.
use crate::{
	Controller,
	kube_transport::{Exec, KubeTransport, Outcome},
};
use aidash_runner_protocol::control::{Probe, Resources};
use aidash_runner_protocol::version::{NodeGuardManifest, SandboxManifest};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use k8s_openapi::api::core::v1::Pod;
use serde_json::{Value as V, json};
use std::time::Duration;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

pub(crate) enum Profile {
	Admission,
	Query(Vec<u8>),
	Document {
		original: Vec<u8>,
		args: Vec<String>,
	},
}

fn ready(p: &Pod) -> bool {
	p.metadata.deletion_timestamp.is_none()
		&& p.status
			.as_ref()
			.and_then(|s| s.conditions.as_ref())
			.is_some_and(|v| v.iter().any(|c| c.type_ == "Ready" && c.status == "True"))
}

fn manifest(config: &V, id: Uuid, profile: &Profile) -> Result<Pod> {
	let journal = matches!(profile, Profile::Query(_));
	let security = json!({"allowPrivilegeEscalation":false,"readOnlyRootFilesystem":true,
    "runAsNonRoot":true,"runAsUser":10000,"runAsGroup":10000,
    "capabilities":{"drop":["ALL"]},"seccompProfile":{"type":"RuntimeDefault"}});
	let limits =
		json!({"cpu":config["cpu"].to_string(),"memory":config["memory_bytes"].to_string()});
	let mut labels =
		json!({"aidash-sandbox":"true","aidash-area":id.to_string(),"aidash-isolated":"true"});
	if journal {
		labels["aidash-journal"] = json!("true");
	}
	let mut volumes = vec![];
	let mut mounts = vec![];
	for (name, path, key) in [
		("work", "/work", "working_bytes"),
		("temp", "/tmp", "temporary_bytes"),
	] {
		volumes.push(
			json!({"name":name,"emptyDir":{"medium":"Memory","sizeLimit":config[key].to_string()}}),
		);
		mounts.push(json!({"name":name,"mountPath":path,"readOnly":journal}));
	}
	let mut containers = vec![];
	if matches!(profile, Profile::Document { .. }) {
		volumes.push(json!({"name":"references","emptyDir":{"sizeLimit":"16Mi"}}));
		mounts.push(json!({"name":"references","mountPath":"/references","readOnly":true}));
		containers.push(json!({"name":"stage","image":config["image"],"command":["sleep","720"],
            "securityContext":security,"volumeMounts":[{"name":"references","mountPath":"/references"}],
            "resources":{"requests":{"cpu":"10m","memory":"8Mi"},"limits":{"cpu":"250m","memory":"64Mi"}}}));
	}
	containers.insert(
		0,
		json!({"name":"execution","image":config["image"],"command":["sleep","720"],
    "securityContext":security,"volumeMounts":mounts,"resources":{"requests":{"cpu":"100m","memory":"64Mi"},"limits":limits},
    "env":[{"name":"HOME","value":"/tmp/home"},{"name":"OPENBLAS_NUM_THREADS","value":"1"}]}),
	);
	let mut pod = json!({"apiVersion":"v1","kind":"Pod","metadata":{"name":format!("operation-{id}"),"labels":labels},
        "spec":{"runtimeClassName":config["runtime_class"],"resources":{"limits":limits},
        "restartPolicy":"Never","automountServiceAccountToken":false,"enableServiceLinks":false,
        "hostNetwork":false,"hostPID":false,"hostIPC":false,"shareProcessNamespace":false,
        "dnsPolicy":"None","dnsConfig":{"nameservers":["127.0.0.1"]},"securityContext":{"fsGroup":10000},
        "terminationGracePeriodSeconds":1,"containers":containers,"volumes":volumes}});
	for (key, setting) in [
		("nodeSelector", "node_selector"),
		("tolerations", "tolerations"),
	] {
		if let Some(value) = config.get(setting) {
			pod["spec"][key] = value.clone();
		}
	}
	Ok(serde_json::from_value(pod)?)
}

async fn execute(
	kube: &dyn KubeTransport,
	pod: &str,
	container: &str,
	command: Vec<String>,
	input: Vec<u8>,
	cap: usize,
	seconds: u64,
) -> Result<Vec<u8>> {
	let result = kube
		.exec(Exec {
			pod: pod.into(),
			container: container.into(),
			command,
			input,
			cap,
			deadline: Duration::from_secs(seconds),
		})
		.await;
	ensure!(
		matches!(result.outcome,Outcome::Remote(s) if s.status.as_deref()==Some("Success"))
			&& !result.stdout.truncated,
		"sandbox execution unconfirmed"
	);
	Ok(result.stdout.data)
}

struct Guard<'a> {
	kube: &'a dyn KubeTransport,
	name: String,
	container: &'a str,
	binding: V,
}
impl Guard<'_> {
	async fn call(&self, action: &str, extra: V) -> Result<V> {
		let mut body = self.binding.clone();
		body["action"] = json!(action);
		body.as_object_mut()
			.unwrap()
			.extend(extra.as_object().unwrap().clone());
		let raw = execute(
			self.kube,
			&self.name,
			self.container,
			vec!["/opt/aidash/aidash-node-guard".into()],
			serde_json::to_vec(&body)?,
			6 << 20,
			45,
		)
		.await?;
		Ok(serde_json::from_slice(&raw)?)
	}
	async fn freeze(&self) -> Result<()> {
		let proof = self.call("freeze", json!({"idle_seconds":60})).await?;
		ensure!(
			proof["writer_frozen"] == true
				&& proof["pod_uid"] == self.binding["pod_uid"]
				&& proof["container_id"] == self.binding["container_id"],
			"freeze unconfirmed"
		);
		Ok(())
	}
	async fn read(&self, path: &str, limit: usize) -> Result<Vec<u8>> {
		let mut bytes = Vec::new();
		loop {
			let part = self
				.call("read", json!({"path":path,"offset":bytes.len()}))
				.await?;
			let chunk = STANDARD.decode(part["data"].as_str().context("missing file")?)?;
			ensure!(bytes.len() + chunk.len() <= limit, "file exceeds budget");
			bytes.extend_from_slice(&chunk);
			if chunk.len() < 4 << 20 {
				return Ok(bytes);
			}
		}
	}
}

fn verify_isolation(report: &V, e: &Resources) -> Result<()> {
	ensure!(
		report["protocol"] == "aidash-admission-probe/2"
			&& report["kernel"]
				.as_str()
				.is_some_and(|k| k.to_ascii_lowercase().contains("gvisor"))
			&& report["uid"] == 10000
			&& report["process_limit"] == e.processes
			&& report["guest_capacity_verified"] == e.processes.saturating_sub(16).max(1)
			&& report["physical_page_size"].as_u64().is_some_and(|n| n > 0)
			&& [
				"root_read_only",
				"service_account_absent",
				"host_sockets_absent",
				"fork_denied"
			]
			.iter()
			.all(|k| report[*k] == true)
			&& report["egress_denied"] == json!({"1.1.1.1":true,"169.254.169.254":true})
			&& report["disk_enforced"] == json!({"/work":true,"/tmp":true}),
		"isolation evidence mismatch"
	);
	Ok(())
}

impl Controller {
	pub(crate) async fn prove_admission(&self) -> Result<()> {
		ensure!(self.probe.get().is_none(), "already admitted");
		self.recover_isolated().await?;
		let policy = serde_json::from_value(json!({
			"apiVersion":"networking.k8s.io/v1","kind":"NetworkPolicy",
			"metadata":{"name":"aidash-isolated-deny-all"},
			"spec":{"podSelector":{"matchLabels":{"aidash-isolated":"true"}},"policyTypes":["Ingress","Egress"],"ingress":[],"egress":[]}
		}))?;
		self.kube.apply_policy(&policy).await?;
		let resources =
			serde_json::from_value(self.ephemeral(Uuid::new_v4(), Profile::Admission).await?)?;
		self.probe
			.set(Probe { resources })
			.map_err(|_| anyhow::anyhow!("duplicate proof"))
	}
	pub(crate) async fn ephemeral(&self, id: Uuid, profile: Profile) -> Result<V> {
		let mut pod = manifest(&self.config, id, &profile)?;
		let instance = self
			.index()
			.map_err(|_| anyhow::anyhow!("missing instance"))?
			.instance;
		pod.metadata
			.labels
			.get_or_insert_default()
			.insert("aidash-instance".into(), instance.to_string());
		let name = format!("operation-{id}");
		let created = self.kube.create(&pod).await?;
		let uid = created.metadata.uid.context("pod uid")?;
		let result = async {
			let live = timeout(Duration::from_secs(90), async {
				loop {
					let current = self.kube.get(&name).await?.context("missing sandbox")?;
					ensure!(current.metadata.uid.as_ref() == Some(&uid), "pod replaced");
					if ready(&current) {
						return Ok::<_, anyhow::Error>(current);
					}
					sleep(Duration::from_millis(200)).await;
				}
			})
			.await??;
			self.run_profile(id, &live, &name, profile).await
		}
		.await;
		self.kube
			.delete(&name, &uid, Duration::from_secs(70))
			.await?;
		result
	}
	async fn run_profile(&self, id: Uuid, pod: &Pod, name: &str, profile: Profile) -> Result<V> {
		let cfg = &self.config;
		let gc = &cfg["node_guard"];
		let node = pod
			.spec
			.as_ref()
			.and_then(|p| p.node_name.as_ref())
			.context("node")?;
		let cid = pod
			.status
			.as_ref()
			.and_then(|s| s.container_statuses.as_ref())
			.and_then(|s| s.iter().find(|c| c.name == "execution"))
			.and_then(|c| c.container_id.as_deref())
			.and_then(|s| s.strip_prefix("containerd://"))
			.context("container")?;
		let guards = self
			.kube
			.namespace(gc["namespace"].as_str().context("guard namespace")?)
			.unwrap_or_else(|| self.kube.clone());
		let mut found = guards
			.list(gc["selector"].as_str().context("guard selector")?)
			.await?
			.into_iter()
			.filter(|p| {
				ready(p) && p.spec.as_ref().and_then(|s| s.node_name.as_ref()) == Some(node)
			});
		let guard = Guard {
			kube: guards.as_ref(),
			name: found
				.next()
				.and_then(|p| p.metadata.name)
				.context("guard")?,
			container: gc["container"].as_str().unwrap_or("guard"),
			binding: json!({"area_id":id.to_string(),"pod_uid":pod.metadata.uid,"epoch":1,"image":cfg["image"],"container_id":cid}),
		};
		ensure!(found.next().is_none(), "ambiguous guard");
		if matches!(profile, Profile::Admission) {
			let guard_manifest: NodeGuardManifest = serde_json::from_slice(
				&execute(
					guard.kube,
					&guard.name,
					guard.container,
					vec![
						"/opt/aidash/aidash-node-guard".into(),
						"--capabilities".into(),
					],
					vec![],
					16384,
					10,
				)
				.await?,
			)?;
			let sandbox: SandboxManifest = serde_json::from_slice(
				&execute(
					self.kube.as_ref(),
					name,
					"execution",
					vec![crate::SANDBOX_TOOLS.into(), "--capabilities".into()],
					vec![],
					16384,
					10,
				)
				.await?,
			)?;
			let local = crate::ControlPlane::handshake(self)
				.await
				.map_err(|_| anyhow::anyhow!("missing protocol requirements"))?;
			ensure!(
				local.node_guard.accepts(
					&guard_manifest,
					&[
						"limits",
						"freeze",
						"read",
						"terminate",
						"v2_limits",
						"v2_ready",
						"node-cache"
					]
				) && local
					.sandbox
					.accepts(&sandbox, &["render", "overlay", "browser"]),
				"incompatible Runner peer"
			);
		}
		let result = self.evaluate(&guard, name, profile).await;
		ensure!(
			guard.call("terminate", json!({})).await?["termination_confirmed"] == true,
			"unconfirmed termination"
		);
		result
	}

	async fn evaluate(&self, guard: &Guard<'_>, name: &str, profile: Profile) -> Result<V> {
		let cfg = &self.config;
		let tasks = cfg["host_tasks"].as_u64().unwrap_or(512);
		let processes = cfg["processes"].as_u64().unwrap_or(128);
		let limits=guard.call("limits",json!({"cpu":cfg["cpu"],"memory_bytes":cfg["memory_bytes"],"processes":processes,"host_tasks":tasks,"working_bytes":cfg["working_bytes"],"temporary_bytes":cfg["temporary_bytes"]})).await?;
		let resources: Resources = serde_json::from_value(limits.clone())?;
		ensure!(
			resources.host_tasks == tasks
				&& resources.processes == processes
				&& resources.swap_bytes == 0
				&& Some(resources.cpu) == cfg["cpu"].as_f64()
				&& resources.memory_bytes == cfg["memory_bytes"]
				&& resources.working_bytes
					>= cfg["working_bytes"].as_u64().context("work limit")?
				&& resources.temporary_bytes
					>= cfg["temporary_bytes"].as_u64().context("tmp limit")?,
			"resource evidence mismatch"
		);
		let kube = self.kube.as_ref();
		// Apply the same hard process ceiling to the native renderer and the
		// isolated Python entry points before replacing the launcher.
		let launch = match &profile {
			Profile::Document { args, .. }
				if args.first().is_some_and(|s| s == crate::SANDBOX_TOOLS) =>
			{
				"os.execv(sys.argv[2],sys.argv[2:])"
			}
			_ => "os.execv(sys.executable,[sys.executable,'-I','-B']+sys.argv[2:])",
		};
		let mut command = vec![
			"python3".into(),
			"-I".into(),
			"-B".into(),
			"-c".into(),
			format!(
				"import os,sys,resource; n=int(sys.argv[1]); resource.setrlimit(resource.RLIMIT_NPROC,(n,n)); {launch}"
			),
			processes.to_string(),
		];
		match profile {
			Profile::Admission => {
				command.extend([
					"/opt/aidash/probe.py".into(),
					cfg["working_bytes"].to_string(),
					cfg["temporary_bytes"].to_string(),
				]);
				let report = execute(kube, name, "execution", command, vec![], 1 << 20, 60).await?;
				verify_isolation(&serde_json::from_slice(&report)?, &resources)?;
				verify_freeze(kube, name, guard).await?;
				Ok(limits)
			}
			Profile::Query(payload) => {
				command.extend(["-c".into(),"import json,sys; request=json.load(sys.stdin); exec(request['code'],{'journal':lambda: request['journal']})".into()]);
				let stdout =
					execute(kube, name, "execution", command, payload, 1 << 20, 60).await?;
				guard.freeze().await?;
				Ok(
					json!({"status":"completed","stdout":STANDARD.encode(stdout),"writer_frozen":true,"termination_confirmed":true}),
				)
			}
			Profile::Document { original, args } => {
				execute(
					kube,
					name,
					"stage",
					vec![
						"sh".into(),
						"-c".into(),
						"cat > /references/original".into(),
					],
					original,
					1024,
					45,
				)
				.await?;
				command.extend(args);
				let stdout =
					execute(kube, name, "execution", command, vec![], 1 << 20, 600).await?;
				guard.freeze().await?;
				let summary: V = serde_json::from_slice(&stdout)?;
				ensure!(summary["state"].is_string(), "document result");
				let mut budget = usize::try_from(resources.working_bytes)?.min(64 << 20);
				let mut files = json!({});
				for key in ["output", "outline"] {
					if let Some(path) = summary[key].as_str() {
						ensure!(
							matches!(path, "page.png" | "outline.json" | "extracted.txt"),
							"unexpected output file"
						);
						let data = guard.read(path, budget).await?;
						budget -= data.len();
						files[path] = json!(STANDARD.encode(data));
					}
				}
				Ok(
					json!({"status":"completed","summary":summary,"files":files,"termination_confirmed":true}),
				)
			}
		}
	}
}

async fn verify_freeze(kube: &dyn KubeTransport, name: &str, guard: &Guard<'_>) -> Result<()> {
	// The writer survives the launching exec. Its stdio must not hold the websocket open.
	execute(kube,name,"execution",vec!["sh".into(),"-c".into(),
    "python3 -I -c 'import time,os\nwhile True:\n with open(\"/work/new\",\"w\") as f: f.write(str(time.monotonic_ns()))\n os.replace(\"/work/new\",\"/work/tick\"); time.sleep(0.01)' </dev/null >/dev/null 2>&1 & while ! test -s /work/tick; do sleep 0.05; done; first=$(cat /work/tick); sleep 0.1; test \"$first\" != \"$(cat /work/tick)\"".into()],vec![],1024,10).await?;
	guard.freeze().await?;
	let first = guard.read("tick", 64).await?;
	sleep(Duration::from_millis(300)).await;
	ensure!(
		std::str::from_utf8(&first)?.parse::<f64>()? > 0.0
			&& first == guard.read("tick", 64).await?,
		"writer still active"
	);
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn admission_requires_both_egress_checks_and_guest_capacity() {
		let resources = Resources {
			cpu: 1.,
			memory_bytes: 1 << 30,
			working_bytes: 4096,
			temporary_bytes: 4096,
			host_tasks: 512,
			processes: 128,
			swap_bytes: 0,
		};
		let report = json!({"protocol":"aidash-admission-probe/2","kernel":"gVisor","uid":10000,
            "process_limit":128,"guest_capacity_verified":112,"physical_page_size":4096,
            "root_read_only":true,"service_account_absent":true,"host_sockets_absent":true,"fork_denied":true,
            "egress_denied":{"1.1.1.1":true,"169.254.169.254":true},
            "disk_enforced":{"/work":true,"/tmp":true}});
		assert!(verify_isolation(&report, &resources).is_ok());
		for (key, value) in [
			("egress_denied", json!({})),
			("egress_denied", json!({"1.1.1.1":true})),
			("guest_capacity_verified", json!(111)),
			("protocol", json!("aidash-admission-probe/1")),
			("physical_page_size", json!(0)),
		] {
			let mut invalid = report.clone();
			invalid[key] = value;
			assert!(verify_isolation(&invalid, &resources).is_err(), "{key}");
		}
	}

	#[test]
	fn journal_pod_has_no_writable_mount_or_host_authority() -> Result<()> {
		let cfg = json!({"image":"runner","runtime_class":"runsc","cpu":1,"memory_bytes":1073741824,"working_bytes":4096,"temporary_bytes":4096});
		let pod = manifest(&cfg, Uuid::new_v4(), &Profile::Query(vec![]))?;
		let pod = serde_json::to_value(pod)?;
		assert_eq!(pod["metadata"]["labels"]["aidash-journal"], "true");
		let spec = &pod["spec"];
		assert_eq!(spec["automountServiceAccountToken"], false);
		assert_eq!(spec["hostNetwork"], false);
		assert_eq!(spec["containers"].as_array().unwrap().len(), 1);
		let worker = &spec["containers"][0];
		assert_eq!(worker["securityContext"]["runAsUser"], 10000);
		assert_eq!(worker["securityContext"]["readOnlyRootFilesystem"], true);
		assert!(
			worker["volumeMounts"]
				.as_array()
				.unwrap()
				.iter()
				.all(|m| m["readOnly"] == true)
		);
		Ok(())
	}
}
