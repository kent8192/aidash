//! App Pods (#1658 d7, d13, d18). Kubernetes holds all their state: the name of a
//! Pod says which app version and package it runs, and its annotations say when
//! it was last used. No clock ends a Pod that has room.
use crate::{
	AppPodControl, Controller, Reply, bad,
	kube_transport::{Exec, Execution, Outcome},
	refusal, unavailable,
};
use aidash_runner_protocol::{ExecutionPodErrorCode as Code, app_pod::*};
use axum::{body::Bytes, http::StatusCode};
use k8s_openapi::api::core::v1::{ContainerStatus, Pod};
use serde_json::{Value as V, json};
use sha2::{Digest, Sha256};
use std::{
	cmp::Reverse,
	time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::Instant;

const PORT: u16 = 8080;
/// Finds every App Pod, and the network rules that admit only them.
const LABEL: &str = "aidash-app-pod";
const VERSION_LABEL: &str = "aidash.run/app-version";
const KEY: &str = "aidash.run/app-pod";
const ALWAYS_ON: &str = "aidash.run/always-on";
const USED_AT: &str = "aidash.run/used-at";
/// The init container that takes the package, and the container that serves it.
const PACKAGE: &str = "package";
const APP: &str = "app";
const TOOLS: &str = "/opt/aidash/app_pod";
/// `used-at` is written again only when it is older than this.
const USE_STEP: i64 = 60;
/// A Pod whose last request is younger than this is in use, so it stays.
const IN_USE: i64 = 2 * USE_STEP;
/// The supervisor finishes open requests in less than this (#1658 d12, d13).
const GRACE_SECONDS: i64 = 50;
/// A Pod that is not ready after this has no viewer waiting for it any more.
const ABANDONED: i64 = 120;
/// Kubernetes needs a moment to hand the room of an ended Pod to a waiting one.
const ROOM_STEP: Duration = Duration::from_secs(15);
const TOOL_OUTPUT: usize = 9 << 20;

fn now() -> i64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |time| time.as_secs().cast_signed())
}

fn hash(parts: &[&str]) -> String {
	let mut hex = hex::encode(Sha256::digest(parts.join("\0")));
	hex.truncate(32);
	hex
}

fn version_label(tenant: &str, app: &str, version: &str) -> String {
	hash(&[tenant, app, version])
}

fn is_digest(value: &str) -> bool {
	value.len() == 64
		&& value
			.bytes()
			.all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn named(value: &str) -> bool {
	(1..=253).contains(&value.len()) && !value.chars().any(char::is_control)
}

fn pod_name(key: &AppPodKey) -> Reply<String> {
	if ![&key.tenant, &key.app, &key.version]
		.iter()
		.all(|part| named(part))
		|| !is_digest(&key.package)
	{
		return Err(bad());
	}
	Ok(format!(
		"app-{}",
		hash(&[&key.tenant, &key.app, &key.version, &key.package])
	))
}

fn annotation<'a>(pod: &'a Pod, name: &str) -> Option<&'a str> {
	pod.metadata
		.annotations
		.as_ref()?
		.get(name)
		.map(String::as_str)
}
fn key_of(pod: &Pod) -> Option<AppPodKey> {
	serde_json::from_str(annotation(pod, KEY)?).ok()
}
fn used_at(pod: &Pod) -> i64 {
	annotation(pod, USED_AT)
		.and_then(|at| at.parse().ok())
		.unwrap_or(0)
}
fn always_on(pod: &Pod) -> bool {
	annotation(pod, ALWAYS_ON) == Some("true")
}
fn ending(pod: &Pod) -> bool {
	pod.metadata.deletion_timestamp.is_some()
}
fn condition(pod: &Pod, kind: &str, status: &str) -> Option<String> {
	pod.status
		.iter()
		.flat_map(|s| s.conditions.iter().flatten())
		.find(|c| c.type_ == kind && c.status == status)
		.map(|c| c.reason.clone().unwrap_or_default())
}
fn ready(pod: &Pod) -> bool {
	!ending(pod) && condition(pod, "Ready", "True").is_some()
}
fn unschedulable(pod: &Pod) -> bool {
	condition(pod, "PodScheduled", "False").as_deref() == Some("Unschedulable")
}
fn phase(pod: &Pod) -> &str {
	pod.status
		.as_ref()
		.and_then(|s| s.phase.as_deref())
		.unwrap_or_default()
}
fn container<'a>(pod: &'a Pod, name: &str) -> Option<&'a ContainerStatus> {
	let status = pod.status.as_ref()?;
	status
		.init_container_statuses
		.iter()
		.flatten()
		.chain(status.container_statuses.iter().flatten())
		.find(|container| container.name == name)
}
fn awaits_package(pod: &Pod) -> bool {
	container(pod, PACKAGE)
		.and_then(|c| c.state.as_ref())
		.is_some_and(|state| state.running.is_some())
}
/// Why a container of the Pod does not start, when waiting does not help.
fn broken(pod: &Pod) -> Option<String> {
	[PACKAGE, APP].iter().find_map(|name| {
		let state = container(pod, name)?.state.as_ref()?;
		let waiting = state.waiting.as_ref()?;
		let reason = waiting.reason.as_deref()?;
		matches!(
			reason,
			"CrashLoopBackOff"
				| "ImagePullBackOff"
				| "ErrImagePull"
				| "InvalidImageName"
				| "CreateContainerConfigError"
		)
		.then(|| match reason {
			"CrashLoopBackOff" => "the app ends right after it starts".to_owned(),
			_ => format!("the App Pod image cannot start ({reason})"),
		})
	})
}
fn quota_refused(error: &anyhow::Error) -> bool {
	matches!(
		error.downcast_ref::<kube::Error>(),
		Some(kube::Error::Api(status)) if status.code == 403 && status.message.contains("quota")
	)
}
fn exists(error: &anyhow::Error) -> bool {
	matches!(
		error.downcast_ref::<kube::Error>(),
		Some(kube::Error::Api(status)) if status.code == 409
	)
}
fn succeeded(execution: &Execution) -> bool {
	matches!(&execution.outcome, Outcome::Remote(status) if status.status.as_deref() == Some("Success"))
}

/// The Pods to end for room, the first one first. One that is ready goes only
/// when nobody uses it, the longest unused first and those an admin keeps on last.
fn reclaimable<'a>(pods: &'a [Pod], wanted: &str, now: i64) -> Vec<&'a Pod> {
	let mut found: Vec<&Pod> = pods
		.iter()
		.filter(|pod| pod.metadata.name.as_deref() != Some(wanted) && !ending(pod))
		.filter(|pod| now - used_at(pod) >= if ready(pod) { IN_USE } else { ABANDONED })
		.collect();
	found.sort_by_key(|pod| (ready(pod), always_on(pod), used_at(pod)));
	found
}

impl Controller {
	fn app_image(&self) -> Reply<&str> {
		self.config["app_pods"]["image"].as_str().ok_or_else(|| {
			refusal(
				StatusCode::CONFLICT,
				Code::SettingsMismatch,
				"This Deployment has no App Pod image",
			)
		})
	}

	/// The Egress gateway of the Tenant. The Viewer Token of each request is what
	/// it admits, so the address holds no credential.
	fn app_proxy(&self, tenant: &str) -> Reply<&str> {
		self.config["tenant_proxy_endpoints"][tenant]
			.as_str()
			.or_else(|| self.config["proxy_endpoint"].as_str())
			.filter(|endpoint| endpoint.starts_with("http://") && !endpoint.contains('@'))
			.ok_or_else(unavailable)
	}

	fn app_pod(&self, name: &str, wanted: &EnsureAppPod) -> Reply<Pod> {
		let key = &wanted.key;
		let image = self.app_image()?;
		let proxy = self.app_proxy(&key.tenant)?;
		let config = |name: &str, empty: V| self.config.get(name).cloned().unwrap_or(empty);
		let closed = json!({
			"readOnlyRootFilesystem": true,
			"allowPrivilegeEscalation": false,
			"capabilities": {"drop": ["ALL"]},
		});
		let package = |read_only: bool| json!({"name": "package", "mountPath": "/app/pkg", "readOnly": read_only});
		serde_json::from_value(json!({
			"apiVersion": "v1",
			"kind": "Pod",
			"metadata": {
				"name": name,
				"labels": {
					"aidash-sandbox": "true",
					LABEL: "true",
					VERSION_LABEL: version_label(&key.tenant, &key.app, &key.version),
				},
				"annotations": {
					KEY: serde_json::to_string(key).map_err(|_| bad())?,
					ALWAYS_ON: wanted.always_on.to_string(),
					USED_AT: now().to_string(),
					// An open app never keeps a node alive (#1658 d18).
					"cluster-autoscaler.kubernetes.io/safe-to-evict": "true",
				},
			},
			"spec": {
				"runtimeClassName": self.config["runtime_class"].as_str().unwrap_or("runsc"),
				"restartPolicy": "Always",
				"terminationGracePeriodSeconds": GRACE_SECONDS,
				"automountServiceAccountToken": false,
				"enableServiceLinks": false,
				"dnsPolicy": "None",
				"dnsConfig": {"nameservers": ["127.0.0.1"]},
				"nodeSelector": config("node_selector", json!({})),
				"tolerations": config("tolerations", json!([])),
				"securityContext": {
					"runAsNonRoot": true,
					"runAsUser": 10_000,
					"runAsGroup": 10_000,
					"fsGroup": 10_000,
				},
				"volumes": [
					{"name": "package", "emptyDir": {"medium": "Memory", "sizeLimit": "128Mi"}},
					// A bundled tool's packages unpack here, up to 128 MiB of them.
					{"name": "tmp", "emptyDir": {"medium": "Memory", "sizeLimit": "192Mi"}},
				],
				"initContainers": [{
					"name": PACKAGE,
					"image": image,
					"command": ["python3", "-I", format!("{TOOLS}/receive.py"), "wait", "/app/pkg"],
					"resources": {
						"requests": {"cpu": "50m", "memory": "128Mi"},
						"limits": {"cpu": "500m", "memory": "512Mi"},
					},
					"securityContext": closed,
					"volumeMounts": [package(false)],
				}],
				"containers": [{
					"name": APP,
					"image": image,
					"env": [
						{"name": "AIDASH_APP_PKG_DIR", "value": "/app/pkg/files"},
						{"name": "HTTP_PROXY", "value": proxy},
						{"name": "http_proxy", "value": proxy},
					],
					"ports": [{"name": "app", "containerPort": PORT}],
					"readinessProbe": {
						"httpGet": {"path": "/_health", "port": PORT},
						"periodSeconds": 1,
						"timeoutSeconds": 2,
						"failureThreshold": 5,
					},
					"resources": {
						"requests": {"cpu": "50m", "memory": "128Mi"},
						"limits": {"cpu": "500m", "memory": "512Mi"},
					},
					"securityContext": closed,
					"volumeMounts": [package(true), {"name": "tmp", "mountPath": "/tmp"}],
				}],
			},
		}))
		.map_err(|_| bad())
	}

	async fn app_pods(&self) -> Reply<Vec<Pod>> {
		self.kube
			.list(&format!("{LABEL}=true"))
			.await
			.map_err(|_| unavailable())
	}

	/// Ends a Pod in the background, because its last requests may take a while.
	fn end_app_pod(&self, pod: &Pod) -> Reply<tokio::task::JoinHandle<bool>> {
		let name = pod.metadata.name.clone().ok_or_else(unavailable)?;
		let uid = pod.metadata.uid.clone().ok_or_else(unavailable)?;
		let kube = self.kube.clone();
		Ok(tokio::spawn(async move {
			let limit = Duration::from_secs(GRACE_SECONDS.cast_unsigned() + 15);
			match kube.delete(&name, &uid, limit).await {
				Ok(()) => true,
				Err(error) => {
					tracing::warn!(%error, pod = name, "an App Pod did not end");
					false
				}
			}
		}))
	}

	/// Asks for the room of one other App Pod. The caller asks again until its
	/// own Pod runs.
	async fn make_app_room(&self, wanted: &str) -> Reply<AppPodState> {
		let mut last = self.app_room.lock().await;
		let pods = self.app_pods().await?;
		if pods.iter().any(ending) || last.is_some_and(|at| at.elapsed() < ROOM_STEP) {
			return Ok(AppPodState::Starting);
		}
		let Some(pod) = reclaimable(&pods, wanted, now()).first().copied() else {
			return Ok(AppPodState::NoRoom);
		};
		tracing::info!(pod = pod.metadata.name, "ending an unused App Pod for room");
		self.end_app_pod(pod)?;
		*last = Some(Instant::now());
		Ok(AppPodState::Starting)
	}

	/// Notes that the Pod is used, and how it is kept.
	async fn note_app_use(&self, name: &str, pod: &Pod, keep: bool) {
		let at = now();
		if at - used_at(pod) < USE_STEP && always_on(pod) == keep {
			return;
		}
		let patch = json!({"metadata": {
			"uid": pod.metadata.uid,
			"annotations": {USED_AT: at.to_string(), ALWAYS_ON: keep.to_string()},
		}});
		if let Err(error) = self.kube.patch(name, patch).await {
			tracing::warn!(%error, pod = name, "the use of an App Pod was not noted");
		}
	}

	async fn app_pod_state(&self, name: &str, pod: &Pod) -> Reply<AppPodState> {
		if ending(pod) {
			return Ok(AppPodState::Starting);
		}
		if matches!(phase(pod), "Failed" | "Succeeded") {
			// The node took it back. The next request creates it again.
			self.end_app_pod(pod)?;
			return Ok(AppPodState::Starting);
		}
		if unschedulable(pod) {
			return self.make_app_room(name).await;
		}
		if let Some(reason) = broken(pod) {
			return Ok(AppPodState::Failed { reason });
		}
		if awaits_package(pod) {
			return Ok(AppPodState::NeedsPackage { pod: name.into() });
		}
		let address = pod.status.as_ref().and_then(|s| s.pod_ip.as_deref());
		Ok(match address.filter(|_| ready(pod)) {
			Some(ip) if ip.contains(':') => AppPodState::Ready {
				address: format!("[{ip}]:{PORT}"),
			},
			Some(ip) => AppPodState::Ready {
				address: format!("{ip}:{PORT}"),
			},
			None => AppPodState::Starting,
		})
	}

	async fn ready_app_pod(&self, key: &AppPodKey) -> Reply<(String, Pod)> {
		let name = pod_name(key)?;
		let pod = self
			.kube
			.get(&name)
			.await
			.map_err(|_| unavailable())?
			.filter(ready)
			.ok_or_else(|| {
				refusal(
					StatusCode::SERVICE_UNAVAILABLE,
					Code::PodUnavailable,
					"the App Pod is not ready",
				)
			})?;
		Ok((name, pod))
	}
}

#[async_trait::async_trait]
impl AppPodControl for Controller {
	async fn ensure_app_pod(&self, wanted: EnsureAppPod) -> Reply<AppPodState> {
		let name = pod_name(&wanted.key)?;
		let lock = self.session_lock(format!("app-pod:{name}"))?;
		let _held = lock.lock().await;
		if let Some(pod) = self.kube.get(&name).await.map_err(|_| unavailable())? {
			self.note_app_use(&name, &pod, wanted.always_on).await;
			return self.app_pod_state(&name, &pod).await;
		}
		self.require_admission()?;
		match self.kube.create(&self.app_pod(&name, &wanted)?).await {
			Ok(_) => Ok(AppPodState::Starting),
			Err(error) if exists(&error) => Ok(AppPodState::Starting),
			Err(error) if quota_refused(&error) => self.make_app_room(&name).await,
			Err(error) => {
				tracing::warn!(%error, pod = name, "an App Pod was not created");
				Err(unavailable())
			}
		}
	}

	async fn receive_app_package(&self, pod: &str, package: Bytes) -> Reply<AppPackageReceived> {
		let held = self
			.kube
			.get(pod)
			.await
			.map_err(|_| unavailable())?
			.filter(|pod| !ending(pod));
		let key = held.as_ref().and_then(key_of).ok_or_else(|| {
			refusal(
				StatusCode::NOT_FOUND,
				Code::OperationNotFound,
				"no App Pod has this name",
			)
		})?;
		if hex::encode(Sha256::digest(&package)) != key.package {
			return Err(crate::changed());
		}
		if !held.as_ref().is_some_and(awaits_package) {
			// An earlier request already brought it.
			return Ok(AppPackageReceived { received: false });
		}
		let sent = self
			.kube
			.exec_stream(
				Exec {
					pod: pod.into(),
					container: PACKAGE.into(),
					command: [
						"python3",
						"-I",
						&format!("{TOOLS}/receive.py"),
						"receive",
						"/app/pkg",
						&key.package,
					]
					.map(String::from)
					.into(),
					input: vec![],
					cap: 4096,
					deadline: Duration::from_secs(60),
				},
				Box::new(std::io::Cursor::new(package)),
			)
			.await;
		if !succeeded(&sent) {
			tracing::warn!(pod, outcome = ?sent.outcome,
				stderr = %String::from_utf8_lossy(&sent.stderr.data), "an app package was not received");
			return Err(unavailable());
		}
		Ok(AppPackageReceived { received: true })
	}

	async fn stop_app_pods(&self, named: StopAppPods) -> Reply<AppPodsStopped> {
		let label = version_label(&named.tenant, &named.app, &named.version);
		let pods = self
			.kube
			.list(&format!("{VERSION_LABEL}={label}"))
			.await
			.map_err(|_| unavailable())?;
		let mut ends = vec![];
		for pod in pods.iter().filter(|pod| {
			named.package.is_none() || key_of(pod).map(|key| key.package) == named.package
		}) {
			ends.push(self.end_app_pod(pod)?);
		}
		let deadline = Instant::now() + Duration::from_secs(2);
		let mut ending = 0;
		for end in ends {
			if !matches!(tokio::time::timeout_at(deadline, end).await, Ok(Ok(true))) {
				ending += 1;
			}
		}
		Ok(AppPodsStopped { ending })
	}

	async fn list_app_pods(&self) -> Reply<Vec<AppPodSummary>> {
		let mut pods: Vec<AppPodSummary> = self
			.app_pods()
			.await?
			.iter()
			.filter_map(|pod| {
				Some(AppPodSummary {
					key: key_of(pod)?,
					ready: ready(pod),
					ending: ending(pod),
					failure: broken(pod),
					used_at: used_at(pod),
				})
			})
			.collect();
		pods.sort_by_key(|pod| Reverse(pod.used_at));
		Ok(pods)
	}

	async fn call_app_tool(&self, call: CallAppTool) -> Reply<AppToolReply> {
		if !(1..=TOOL_SECONDS).contains(&call.seconds) || !named(&call.tool) {
			return Err(bad());
		}
		let (name, pod) = self.ready_app_pod(&call.key).await?;
		self.note_app_use(&name, &pod, always_on(&pod)).await;
		let input = serde_json::to_vec(&json!({
			"tool": call.tool,
			"input": call.input,
			"token": call.token,
			"node": call.node,
			"seconds": call.seconds,
			"dependencies": call.dependencies,
		}))
		.map_err(|_| bad())?;
		let ran = self
			.kube
			.exec(Exec {
				pod: name,
				container: APP.into(),
				command: ["python3", "-I", &format!("{TOOLS}/call_tool.py")]
					.map(String::from)
					.into(),
				input,
				cap: TOOL_OUTPUT,
				deadline: Duration::from_secs(u64::from(call.seconds) + 10),
			})
			.await;
		if !succeeded(&ran) || ran.stdout.truncated {
			return Err(unavailable());
		}
		serde_json::from_slice(&ran.stdout.data).map_err(|_| unavailable())
	}
}

#[cfg(test)]
mod tests;
