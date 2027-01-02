use super::*;
use serde::{Deserialize, Serialize};

pub(crate) fn base_reservation(settings: &V) -> Reply<V> {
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

pub(crate) fn reservation(settings: &V) -> Reply<V> {
	let mut res = base_reservation(settings)?;
	if settings["delegated_auth"].as_bool().unwrap_or(false) {
		let extra_cpu = u64::from(aidash_runner_protocol::task::DELEGATED_AUTH_CPU_MILLIS);
		let extra_mem = aidash_runner_protocol::task::DELEGATED_AUTH_MEMORY_BYTES;
		for key in ["start_cpu_millis", "floor_cpu_millis"] {
			let value = positive(&res[key])?
				.checked_add(extra_cpu)
				.ok_or_else(bad)?;
			res[key] = json!(value);
		}
		for key in ["start_memory_bytes", "floor_memory_bytes"] {
			let value = positive(&res[key])?
				.checked_add(extra_mem)
				.ok_or_else(bad)?;
			res[key] = json!(value);
		}
	}
	Ok(res)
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
		// Keep the sample straddling the window boundary when a tick is late.
		let cutoff = t - 600.;
		let first = self
			.rows
			.partition_point(|r| r.0 <= cutoff)
			.saturating_sub(1);
		self.rows.drain(..first);
		let first = self
			.rates
			.partition_point(|r| r.0 <= cutoff)
			.saturating_sub(1);
		self.rates.drain(..first);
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
		let shrink = t - self.rows.first()?.0 >= 600.
			&& self.rows.windows(2).all(|p| p[1].0 - p[0].0 <= 20.)
			&& self.last_shrink_at.is_none_or(|x| t - x >= 600.);
		let step = 128 << 20;
		let peak = self.rows.iter().map(|r| r.1).max()?;
		if u128::from(used) * 5 > u128::from(mem) * 4 {
			mem = used
				.saturating_mul(3)
				.div_ceil(2)
				.div_ceil(step)
				.saturating_mul(step)
				.clamp(mem, ceiling.1)
		} else if shrink && peak.saturating_mul(2) < mem {
			mem = peak
				.saturating_mul(5)
				.div_ceil(4)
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
			} else if shrink
				&& self.rates.first().is_some_and(|r| t - r.0 >= 600.)
				&& self.rates.windows(2).all(|p| p[1].0 - p[0].0 <= 20.)
				&& peak * 2. < cpu as f64
			{
				cpu = round(peak * 1.25).clamp(floor.0, cpu)
			}
		}
		((cpu, mem) != current).then_some((cpu, mem))
	}
}
impl Controller {
	pub(crate) async fn monitor_tasks(&self) {
		if base_transfer::expire(&self.root).is_err() {
			tracing::warn!("Base staging cleanup failed")
		}
		let Ok(pods) = self.placed_pods().await else {
			tracing::error!("Task Pod inventory unavailable");
			return;
		};
		for live::Placed { uid, placement } in pods {
			if let Err(error) = self.monitor_one(&uid, &placement).await {
				tracing::warn!(pod_id=?placement["pod_id"],%error,"Task Pod observation unavailable")
			}
		}
	}
	async fn monitor_one(&self, uid: &str, p: &V) -> Reply<()> {
		let n = name(p);
		let Some(live) = self.kube.get(&n).await.map_err(|_| unavailable())? else {
			return Ok(());
		};
		let prior = self.space_record(p)?;
		if live.metadata.uid.as_deref() != Some(uid)
			|| (!prior["pod_uid"].is_null() && prior["pod_uid"] != uid)
			|| live::placement(&live).as_ref() != Some(p)
		{
			return Err(stale());
		}
		let journal = self.task_journal(p)?;
		let pod = json!(live);
		if pod["metadata"]["labels"]["aidash.run/task-layer"] != p["layer_id"]
			|| pod["metadata"]["labels"]["aidash.run/scratch-space"] != p["scratch_space_id"]
		{
			return Err(stale());
		}
		let retirement = journal.join("retire.json");
		let terminal = load(&retirement)?;
		let ended = observations::terminal_reason(&live);
		// An exited Pod still owns a volume and may have a billing finalizer.
		// Stopping an idle or unready live Pod remains the server's decision.
		if ended.is_some() || terminal["uid"] == uid || prior["unconfirmed_stop"] == true {
			let Ok(_execution) = self.pod_lock(id(&p["pod_id"])?)?.try_lock_owned() else {
				return Ok(());
			};
			let current = self.space_record(p)?;
			if current["pod_uid"] != prior["pod_uid"]
				|| current["task_generation"] != prior["task_generation"]
				|| current["stopped_at"] != prior["stopped_at"]
			{
				return Ok(());
			}
			let reason = current["stop_reason"]
				.as_str()
				.or_else(|| {
					terminal["reason"]
						.as_str()
						.filter(|_| terminal["uid"] == uid)
				})
				.or(ended)
				.unwrap_or("stopped");
			store(
				&retirement,
				&json!({"uid":uid,"generation":p["pod_generation"],"reason":reason}),
			)?;
			let request = json!({"placement":p,"pod_uid":uid,"reason":reason});
			return self.execution_scope(&request)?.stop_pod(&request).await;
		}
		if prior["pod_uid"] != uid {
			return Err(stale());
		}

		// Its containers go one after the other now, and there is nothing left to resize.
		if live.metadata.deletion_timestamp.is_some() {
			return Ok(());
		}
		if observations::condition(&live, "PodResizePending", "True", Some("Infeasible")) {
			tracing::warn!(%uid, pod = %n, "Task Pod resize infeasible");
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
	for i in 0..=66 {
		s.add(f64::from(i * 10) - 60., 500 << 20, i as u64 * 100_000)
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

#[test]
fn shrinking_requires_a_full_window_even_with_jitter() {
	let mut s = Samples::default();
	let target = |s: &Samples| s.decide((500, 512 << 20), (1000, 2 << 30), (100, 256 << 20));
	for i in 0..60 {
		s.add(f64::from(i * 10), 100 << 20, i as u64 * 100_000);
		assert_eq!(target(&s), None, "early shrink at {}s", i * 10);
	}
	s.add(600.5, 100 << 20, 6_000_000);
	assert_eq!(target(&s), Some((500, 256 << 20)));
	for i in 61..=66 {
		s.add(f64::from(i * 10) + 0.5, 100 << 20, i as u64 * 100_000);
	}
	assert_eq!(target(&s), Some((100, 256 << 20)));
	s.add(700., 100 << 20, 7_000_000);
	assert_eq!(target(&s), None);
}
