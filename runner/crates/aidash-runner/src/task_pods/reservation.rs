use super::*;
use serde::{Deserialize, Serialize};

pub(crate) fn reservation(settings: &V) -> Reply<V> {
	let cpu = if let Some(v) = settings.get("cpu_millis") {
		positive(v)?
	} else {
		positive(&settings["cpu"])?
			.checked_mul(1000)
			.ok_or_else(bad)?
	};
	let mem = positive(&settings["memory_bytes"])?;
	let r = &settings["task_reservation"];
	if r.is_null() {
		return Ok(
			json!({"start_cpu_millis":cpu.min(250),"floor_cpu_millis":cpu.min(100),"start_memory_bytes":mem.min(512<<20),"floor_memory_bytes":mem.min(256<<20)}),
		);
	}
	if r.as_object().is_none_or(|o| o.len() != 4)
		|| positive(&r["floor_cpu_millis"])? > positive(&r["start_cpu_millis"])?
		|| positive(&r["start_cpu_millis"])? > cpu
		|| positive(&r["floor_memory_bytes"])? > positive(&r["start_memory_bytes"])?
		|| positive(&r["start_memory_bytes"])? > mem
	{
		return Err(bad());
	}
	Ok(r.clone())
}

fn quantity(q: &str, scale: u64) -> Option<u64> {
	let (whole, frac) = q.split_once('.').unwrap_or((q, ""));
	let base = 10u128.checked_pow(frac.len().try_into().ok()?)?;
	let n = format!("{whole}{frac}")
		.parse::<u128>()
		.ok()?
		.checked_mul(scale as u128)?;
	if n == 0 || n % base != 0 {
		return None;
	}
	(n / base).try_into().ok()
}
pub(super) fn resources(r: &V) -> Option<(u64, u64)> {
	let c = r["cpu"].as_str()?;
	let m = r["memory"].as_str()?;
	let cpu = match c.strip_suffix('m') {
		Some(s) => quantity(s, 1)?,
		None => quantity(c, 1000)?,
	};
	Some((cpu, memory_bytes(m)?))
}
pub(crate) fn memory_bytes(m: &str) -> Option<u64> {
	for (suffix, mul) in [
		("Ki", 1 << 10),
		("Mi", 1 << 20),
		("Gi", 1 << 30),
		("Ti", 1 << 40),
		("K", 1000),
		("M", 1_000_000),
		("G", 1_000_000_000),
		("", 1),
	] {
		if let Some(s) = m.strip_suffix(suffix) {
			return quantity(s, mul);
		}
	}
	None
}

#[derive(Serialize, Deserialize, Default)]
struct Samples {
	pod_uid: String,
	rows: Vec<(f64, u64, u64)>,
	rates: Vec<(f64, f64)>,
	last_shrink_at: Option<f64>,
}
impl Samples {
	fn add(&mut self, t: f64, mem: u64, counter: u64) {
		if let Some(&(prev, _, c)) = self.rows.last() {
			if prev >= t {
				return;
			}
			if counter < c {
				self.rows.clear();
				self.rates.clear()
			}
		}
		self.rows.push((t, mem, counter));
		self.rows.retain(|r| r.0 >= t - 600.);
		self.rates.retain(|r| r.0 >= t - 600.);
		let start = t - 60.;
		for pair in self.rows.windows(2) {
			let (l, r) = (pair[0], pair[1]);
			if l.0 <= start && start < r.0 && (start == l.0 || r.0 - l.0 <= 20.) {
				let delta =
					(counter - l.2) as f64 - (r.2 - l.2) as f64 * (start - l.0) / (r.0 - l.0);
				self.rates.push((t, delta / 60_000.));
				break;
			}
		}
	}
	fn decide(
		&self,
		current: (u64, u64),
		ceiling: (u64, u64),
		floor: (u64, u64),
	) -> Option<(u64, u64)> {
		let &(t, used, _) = self.rows.last()?;
		let (mut cpu, mut mem) = current;
		if cpu > ceiling.0 || mem > ceiling.1 || floor.0 > cpu || floor.1 > mem {
			return None;
		}
		let shrink = t - self.rows.first()?.0 >= 580.
			&& self.rows.windows(2).all(|p| p[1].0 - p[0].0 <= 20.)
			&& self.last_shrink_at.is_none_or(|x| t - x >= 600.);
		let step = 128 << 20;
		let peak = self.rows.iter().map(|r| r.1).max()?;
		if u128::from(used) * 5 > u128::from(mem) * 4 {
			mem = (used.saturating_mul(3) / 2)
				.div_ceil(step)
				.saturating_mul(step)
				.clamp(mem, ceiling.1)
		} else if shrink && peak.saturating_mul(2) < mem {
			mem = (peak.saturating_mul(5) / 4)
				.div_ceil(step)
				.saturating_mul(step)
				.clamp(floor.1, mem)
		}
		if let Some(&(_, rate)) = self.rates.last().filter(|r| r.0 == t) {
			let round = |v: f64| {
				(((v * 1e6).round() / 1e6).ceil() as u64)
					.div_ceil(50)
					.saturating_mul(50)
			};
			let peak = self.rates.iter().map(|r| r.1).fold(0., f64::max);
			if rate * 100. > cpu as f64 * 80. {
				cpu = round(rate * 1.5).clamp(cpu, ceiling.0)
			} else if shrink && peak * 2. < cpu as f64 {
				cpu = round(peak * 1.25).clamp(floor.0, cpu)
			}
		}
		((cpu, mem) != current).then_some((cpu, mem))
	}
}
impl Controller {
	pub(crate) async fn monitor_tasks(&self) {
		let Ok(placements) = self.placements() else {
			tracing::error!("Task placement inventory unavailable");
			return;
		};
		if base_transfer::expire(&self.root).is_err() {
			tracing::warn!("Base staging cleanup failed")
		}
		if self.sweep_layer_readers().await.is_err() {
			tracing::warn!("Task Layer reader inventory unavailable")
		}
		if self.sweep_orphans().await.is_err() {
			tracing::warn!("Task orphan inventory unavailable")
		}
		for (dir, p) in placements {
			if self.monitor_one(&dir, &p).await.is_err() {
				tracing::warn!(pod_id=?p["pod_id"],"Task Pod observation unavailable")
			}
		}
	}
	async fn sweep_orphans(&self) -> Reply<()> {
		let pods = self
			.kube
			.list("aidash.run/task-layer")
			.await
			.map_err(|_| unavailable())?;
		let root = self.root.join("task-pods");
		let seen_path = root.join("orphan-observations.json");
		let mut prior = load(&seen_path)?;
		let mut next = json!({});
		let count_path = root.join("orphans-deleted.json");
		for pod in pods {
			if pod.metadata.deletion_timestamp.is_some() {
				continue;
			}
			let Some(placement) = pod
				.metadata
				.annotations
				.as_ref()
				.and_then(|a| a.get("aidash.run/task-placement"))
				.and_then(|raw| serde_json::from_str::<V>(raw).ok())
			else {
				continue;
			};
			let Some(uid) = pod.metadata.uid else {
				continue;
			};
			let n = name(&placement);
			if pod.metadata.name.as_deref() != Some(&n)
				|| id(&placement["layer_id"]).is_err()
				|| id(&placement["scratch_space_id"]).is_err()
			{
				continue;
			}
			let dir = self.task_folder(&placement)?;
			let g = positive(&placement["pod_generation"])?;
			let _lock = self.task_lock.lock().await;
			let current = load(&dir.join("placement.json"))?;
			let lease = load(&dir.join(format!("lease-{g}.json")))?;
			if (!current.is_null() && name(&current) == n)
				|| lease.as_u64().is_some_and(|end| end > now())
			{
				continue;
			}
			if prior[&n]["uid"] != uid {
				prior[&n] = json!({"uid":uid,"since":now()})
			}
			if now().saturating_sub(positive(&prior[&n]["since"])?) < 120 {
				next[&n] = prior[&n].clone();
				continue;
			}
			self.kube
				.delete(&n, &uid, Duration::from_secs(30))
				.await
				.map_err(|_| unavailable())?;
			let count = load(&count_path)?.as_u64().unwrap_or(0);
			store(&count_path, &count.saturating_add(1).into())?;
		}
		if next != prior || seen_path.exists() {
			store(&seen_path, &next)?
		}
		Ok(())
	}
	async fn monitor_one(&self, dir: &Path, p: &V) -> Reply<()> {
		let n = name(p);
		let Some(live) = self.kube.get(&n).await.map_err(|_| unavailable())? else {
			return Ok(());
		};
		let uid = live.metadata.uid.as_deref().ok_or_else(unavailable)?;
		let journal = dir.join(allocation(p));
		let state_path = journal
			.join("execution-v2-spaces")
			.join(format!("{n}.json"));
		let prior = load(&state_path)?;
		if prior["pod_uid"] != uid {
			return Err(stale());
		}
		let pod = json!(live);
		if pod["metadata"]["labels"]["aidash.run/task-layer"] != p["layer_id"]
			|| pod["metadata"]["labels"]["aidash.run/scratch-space"] != p["scratch_space_id"]
		{
			return Err(stale());
		}
		let ready = pod["status"]["conditions"].as_array().is_some_and(|a| {
			a.iter()
				.any(|c| c["type"] == "Ready" && c["status"] == "True")
		});
		let unready = journal.join("unready.json");
		let mut startup_timeout = false;
		if !ready && pod["status"]["phase"] == "Running" && !p["task_id"].is_null() {
			let seen = load(&unready)?;
			if seen["uid"] != uid {
				store(&unready, &json!({"uid":uid,"at":now()}))?
			} else {
				startup_timeout = now().saturating_sub(positive(&seen["at"])?) >= 300
			}
		} else if unready.exists() {
			fs::remove_file(unready).map_err(|_| unavailable())?
		}
		let retirement = journal.join("retire.json");
		let evicted = pod["status"]["phase"] == "Failed" && pod["status"]["reason"] == "Evicted";
		let oom = pod["status"]["containerStatuses"]
			.as_array()
			.is_some_and(|a| {
				a.iter()
					.any(|c| c["state"]["terminated"]["reason"] == "OOMKilled")
			});
		if evicted || oom {
			store(
				&retirement,
				&json!({"uid":uid,"generation":p["pod_generation"],"reason":if oom{"pod_oom"}else{"pod_evicted"}}),
			)?
		}
		let terminal = load(&retirement)?;
		let idle = |state: &V| {
			!p["task_id"].is_null()
				&& state["admitted"] == true
				&& state["last_command_at"]
					.as_f64()
					.is_some_and(|t| now() as f64 - t >= 300.)
		};
		if terminal["uid"] == uid
			|| startup_timeout
			|| idle(&prior)
			|| prior["unconfirmed_stop"] == true
		{
			let _execution = self.execution_lock.lock().await;
			let current = load(&state_path)?;
			if load(&dir.join("placement.json"))? != *p || current["pod_uid"] != uid {
				return Err(stale());
			}
			let request =
				json!({"placement":p,"scratch_space_id":p["scratch_space_id"],"pod_uid":uid});
			if !startup_timeout
				&& terminal["uid"] != uid
				&& current["unconfirmed_stop"] != true
				&& (!idle(&current) || self.execution_scope(&request)?.has_activity(&request)?)
			{
				return Ok(());
			}
			self.execution_scope(&request)?.stop_pod(&request).await?;
			let reason = if startup_timeout {
				"startup_failed"
			} else {
				terminal["reason"].as_str().unwrap_or("idle")
			};
			return store(
				&journal.join("stopped.json"),
				&json!({"reason":reason,"uid":uid}),
			);
		}

		let res = &pod["spec"]["resources"];
		let Some(current) = resources(&res["requests"]) else {
			return Ok(());
		};
		let cap = resources(&res["limits"]).ok_or_else(unavailable)?;
		let annotations = &pod["metadata"]["annotations"];
		let policy: V = serde_json::from_str(
			annotations["aidash.run/task-reservation"]
				.as_str()
				.ok_or_else(unavailable)?,
		)
		.map_err(|_| unavailable())?;
		let floor = (
			positive(&policy["floor_cpu_millis"])?,
			positive(&policy["floor_memory_bytes"])?,
		);
		let epoch = annotations["aidash.run/epoch"]
			.as_str()
			.and_then(|v| v.parse::<u64>().ok())
			.filter(|v| *v > 0)
			.ok_or_else(unavailable)?;
		let cid = pod["status"]["containerStatuses"]
			.as_array()
			.and_then(|a| {
				a.iter()
					.find(|c| c["name"] == "execution" && !c["state"]["running"].is_null())
			})
			.and_then(|c| c["containerID"].as_str())
			.and_then(|s| s.strip_prefix("containerd://"))
			.ok_or_else(unavailable)?;
		let gc = &self.config["node_guard"];
		let k = self
			.kube
			.namespace(gc["namespace"].as_str().ok_or_else(unavailable)?)
			.ok_or_else(unavailable)?;
		let guards = k
			.list(gc["selector"].as_str().ok_or_else(unavailable)?)
			.await
			.map_err(|_| unavailable())?;
		let mut selected = guards.iter().filter(|g| {
			g.metadata.deletion_timestamp.is_none()
				&& g.spec
					.as_ref()
					.and_then(|s| s.node_name.as_deref())
					.is_some_and(|node| pod["spec"]["nodeName"] == node)
				&& g.status
					.as_ref()
					.and_then(|s| s.conditions.as_ref())
					.is_some_and(|cs| cs.iter().any(|c| c.type_ == "Ready" && c.status == "True"))
		});
		let guard = selected
			.next()
			.and_then(|p| p.metadata.name.clone())
			.ok_or_else(unavailable)?;
		if selected.next().is_some() {
			return Err(unavailable());
		}
		let request = json!({"action":"v2_usage","area_id":Uuid::parse_str(&n[8..40]).map_err(|_|bad())?,"protocol":"aidash-runner/2","container_name":"execution","pod_name":n,"container_id":cid,"epoch":epoch,"pod_uid":uid,"image":self.config["helper_image"]});
		let output = k
			.exec(Exec {
				pod: guard,
				container: gc["container"].as_str().unwrap_or("guard").into(),
				command: vec!["/opt/aidash/aidash-node-guard".into()],
				input: request.to_string().into_bytes(),
				cap: 8192,
				deadline: Duration::from_secs(8),
			})
			.await;
		if !matches!(output.outcome,Outcome::Remote(s) if s.status.as_deref()==Some("Success"))
			|| output.stdout.truncated
		{
			return Err(unavailable());
		}
		let usage: V = serde_json::from_slice(&output.stdout.data).map_err(|_| unavailable())?;
		let path = journal.join("samples.json");
		let mut samples: Samples = serde_json::from_value(load(&path)?)
			.ok()
			.filter(|s: &Samples| s.pod_uid == uid)
			.unwrap_or_else(|| Samples {
				pod_uid: uid.into(),
				..Default::default()
			});
		let t = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap_or_default()
			.as_secs_f64();
		samples.add(
			t,
			usage["memory_current_bytes"]
				.as_u64()
				.ok_or_else(unavailable)?,
			usage["cpu_usage_usec"].as_u64().ok_or_else(unavailable)?,
		);
		if let Some((cpu, mem)) = samples.decide(current, cap, floor) {
			let q = if cpu % 1000 == 0 {
				(cpu / 1000).to_string()
			} else {
				format!("{cpu}m")
			};
			self.kube.resize(&n,json!({"metadata":{"uid":uid,"resourceVersion":live.metadata.resource_version},"spec":{"resources":{"requests":{"cpu":q,"memory":mem.to_string()}}}})).await.map_err(|_|unavailable())?;
			if cpu < current.0 || mem < current.1 {
				samples.last_shrink_at = Some(t);
			}
		}
		store(&path, &json!(samples))
	}
}

#[test]
fn simultaneous_growth_and_shrink_with_counter_reset() {
	let mut s = Samples::default();
	for i in 0..=60 {
		s.add(f64::from(i * 10), 500 << 20, i as u64 * 100_000)
	}
	let target = || s.decide((500, 512 << 20), (1000, 2 << 30), (100, 256 << 20));
	assert_eq!(target(), Some((100, 768 << 20)));
	s.last_shrink_at = Some(599.);
	assert_eq!(
		s.decide((500, 512 << 20), (1000, 2 << 30), (100, 256 << 20)),
		Some((500, 768 << 20))
	);
	s.add(610., 100, 1);
	assert_eq!(s.rows.len(), 1);
	assert!(s.rates.is_empty());
}
