//! Collect evidence from the verified Sentry's cgroup and kubelet volumes.
use super::*;

fn cgroups() -> PathBuf {
	setting("AIDASH_CGROUP_ROOT", "/sys/fs/cgroup").into()
}

fn group(pid: u64) -> Result<PathBuf> {
	ensure!(pid > 1 && pid <= i32::MAX as u64, "invalid Sentry pid");
	let data = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
	let hierarchy = data
		.lines()
		.find_map(|line| line.strip_prefix("0::/"))
		.context("missing cgroup v2 hierarchy")?;
	let current = cgroups().join(relative(hierarchy)?);
	guard::directory(&current)?;
	Ok(current)
}

fn value(path: &Path) -> Result<u64> {
	Ok(fs::read_to_string(path)?.trim().parse()?)
}

fn max_value(path: &Path) -> Result<Option<u64>> {
	let text = fs::read_to_string(path)?;
	match text.trim() {
		"max" => Ok(None),
		other => Ok(Some(other.parse()?)),
	}
}

fn event(data: &str, name: &str) -> Result<u64> {
	for line in data.lines() {
		let mut fields = line.split_whitespace();
		if fields.next() == Some(name) {
			let count = fields.next().context("missing event value")?.parse()?;
			ensure!(fields.next().is_none(), "ambiguous event");
			return Ok(count);
		}
	}
	bail!("missing cgroup event {name}")
}

fn pod_usage(root: &Path, current: &Path, pod: &str) -> Result<V> {
	let systemd = format!("pod{}.slice", pod.replace('-', "_"));
	let cgroupfs = format!("pod{pod}");
	let parent = current
		.ancestors()
		.take_while(|p| p.starts_with(root))
		.find(|p| {
			p.file_name()
				.and_then(|n| n.to_str())
				.is_some_and(|n| n.ends_with(&systemd) || n == cgroupfs)
		})
		.context("execution pod cgroup not found")?;
	let memory = value(&parent.join("memory.current"))?;
	let peak = optional(value(&parent.join("memory.peak")))?.unwrap_or(memory);
	let limit = max_value(&parent.join("memory.max"))?;
	let cpu = event(&fs::read_to_string(parent.join("cpu.stat"))?, "usage_usec")?;
	Ok(
		json!({"memory_current_bytes":memory,"memory_peak_bytes":peak,"memory_limit_bytes":limit,"cpu_usage_usec":cpu,"sampled_at":now()}),
	)
}

pub fn usage(pid: u64, pod: &str) -> Result<V> {
	pod_usage(&cgroups(), &group(pid)?, pod)
}

fn counter(directory: &Path) -> Result<(V, u64)> {
	let mut f = File::open(directory.join("pids.events"))?;
	let stat = f.metadata()?;
	let mut data = String::new();
	f.read_to_string(&mut data)?;
	Ok((json!([stat.dev(), stat.ino()]), event(&data, "max")?))
}

pub fn sample(path: &Path, record: &V) -> Result<()> {
	let baseline = &record["pid_counter"];
	if !host::v2(record) || record["terminated"] == true || baseline.is_null() {
		return Ok(());
	}
	let directory = cgroups().join(relative(field(baseline, "directory")?)?);
	let Ok((id, count)) = counter(&directory) else {
		return Ok(());
	};
	if id != baseline["identity"]
		|| count <= baseline["count"].as_u64().context("invalid counter")?
	{
		return Ok(());
	}
	let _area = lock(&path.with_extension("lock"), true)?;
	let mut current = load(path)?;
	if current["terminated"] != true
		&& current["pid_counter"] == *baseline
		&& guard::same(record, &current)
	{
		current["pid_counter"]["count"] = json!(count);
		current["pid_counter"]["last_rejection"] = json!(now());
		save(path, &current)?;
	}
	Ok(())
}

fn volume(pods: &Path, pod: &str) -> Result<(PathBuf, String, File)> {
	let mut found = None;
	for plugin in ["csi", "local-volume", "gce-pd", "aws-ebs"] {
		let dir = pods
			.join(pod)
			.join(format!("volumes/kubernetes.io~{plugin}"));
		let Some(handle) = optional(guard::directory(&dir))? else {
			continue;
		};
		for entry in unix::Dir::read_from(&handle)? {
			let entry = entry?;
			let name = entry.file_name().to_str()?;
			if matches!(name, "." | "..") {
				continue;
			}
			ensure!(found.is_none(), "exactly one persistent volume required");
			let mut mount = dir.join(name);
			if plugin == "csi" {
				mount.push("mount")
			}
			let file = guard::directory(&mount)?;
			found = Some((mount, name.to_owned(), file));
		}
	}
	found.context("persistent volume missing")
}

fn capacity(stats: &unix::StatVfs) -> Result<u64> {
	stats
		.f_blocks
		.checked_mul(stats.f_frsize)
		.filter(|b| *b > 0)
		.context("filesystem capacity unavailable")
}

pub fn storage(pod: &str, expected: Option<&str>) -> Result<V> {
	let (mount, name, file) = volume(&pods(), pod)?;
	if let Some(expected) = expected {
		ensure!(
			expected == name && name.len() <= 253 && name.split('.').all(host::label),
			"bound persistent volume mismatch"
		);
		let mounts = fs::read_to_string("/proc/self/mountinfo")?;
		let target = mount.to_str().context("volume path")?;
		let options = mounts
			.lines()
			.rev()
			.find_map(|line| {
				let mut fields = line.split_whitespace();
				if fields.nth(4) == Some(target) {
					fields.next()
				} else {
					None
				}
			})
			.context("persistent volume is not mounted")?;
		ensure!(
			options.split(',').any(|opt| opt == "rw"),
			"persistent volume is not mounted read-write"
		);
	}
	let stats = unix::fstatvfs(&file)?;
	let total = capacity(&stats)?;
	let used = stats.f_blocks.saturating_sub(stats.f_bfree) * stats.f_frsize;
	let available = stats
		.f_bavail
		.checked_mul(stats.f_frsize)
		.context("invalid available space")?;
	Ok(
		json!({"volume_name":name,"capacity_bytes":total,"used_bytes":used,"available_bytes":available,"sampled_at":now()}),
	)
}

fn derived(
	memory: u64,
	allocatable: u64,
	threads: u64,
	pids: u64,
	ancestor: u64,
) -> Result<(u64, u64)> {
	ensure!(
		memory > 0 && memory <= allocatable,
		"invalid node or Pod capacity"
	);
	let budget = (9u128 * u128::from(threads.min(pids)))
		.checked_mul(memory.into())
		.context("invalid kernel task limit")?
		/ (10u128 * u128::from(allocatable));
	let host = ancestor.min(budget.try_into()?);
	ensure!(host >= 67, "insufficient host tasks for an Execution Pod");
	Ok((host, (host - 64) / 3))
}

fn ceiling(root: &Path, current: &Path, file: &str) -> Result<Option<u64>> {
	let mut limit = None;
	for dir in current.ancestors().take_while(|p| p.starts_with(root)) {
		if let Some(max) = optional(max_value(&dir.join(file)))?.flatten() {
			limit = Some(limit.map_or(max, |old: u64| old.min(max)));
		}
	}
	Ok(limit)
}

// Cross-products keep admission exact even for fractional CPU quotas.
fn cpu_limit(root: &Path, current: &Path) -> Result<(u64, u64)> {
	let mut minimum = None;
	for dir in current.ancestors().take_while(|p| p.starts_with(root)) {
		let Some(text) = optional(fs::read_to_string(dir.join("cpu.max")).map_err(Into::into))?
		else {
			continue;
		};
		let mut fields = text.split_whitespace();
		let quota = fields.next().context("missing cpu quota")?;
		if quota == "max" {
			continue;
		}
		let quota = quota.parse::<u64>()?;
		let period = fields
			.next()
			.context("missing cpu period")?
			.parse::<u64>()?;
		ensure!(quota > 0 && period > 0, "invalid cpu quota");
		if minimum.is_none_or(|(q, p): (u64, u64)| {
			u128::from(quota) * u128::from(p) < u128::from(q) * u128::from(period)
		}) {
			minimum = Some((quota, period))
		}
	}
	minimum.context("CPU ceiling required")
}

pub fn limits(binding: &mut V, previous: &V) -> Result<V> {
	let pod = field(binding, "pod_uid")?.to_owned();
	let v2 = binding["action"] == "v2_limits";
	let pid = number(binding, "sentry_pid")?;
	let current = group(pid)?;
	let root = cgroups();
	let memory = number(binding, "memory_bytes")?;
	let (host, guest) = if v2 && binding.get("node_allocatable_bytes").is_some() {
		let parent = current.parent().context("cgroup parent")?;
		let ancestor = ceiling(&root, parent, "pids.max")?.unwrap_or(u64::MAX);
		let (tasks, guest) = derived(
			memory,
			number(binding, "node_allocatable_bytes")?,
			value(Path::new("/proc/sys/kernel/threads-max"))?,
			value(Path::new("/proc/sys/kernel/pid_max"))?,
			ancestor,
		)?;
		(tasks, Some(guest))
	} else {
		(number(binding, "host_tasks")?, None)
	};
	ensure!(
		host::identity(pid)?.0 == binding["sentry_start"],
		"Sentry changed"
	);
	fs::write(current.join("memory.swap.max"), "0")?;
	fs::write(current.join("pids.max"), host.to_string())?;
	ensure!(
		value(&current.join("memory.swap.max"))? == 0 && value(&current.join("pids.max"))? == host,
		"Sentry ceilings not applied"
	);
	let (quota, period) = cpu_limit(&root, &current)?;
	let cpu = quota as f64 / period as f64;
	let cpu_matches = if v2 && !binding["cpu_millis"].is_null() {
		u128::from(quota) * 1000 == u128::from(number(binding, "cpu_millis")?) * u128::from(period)
	} else {
		Some(cpu) == binding["cpu"].as_f64()
	};
	ensure!(
		cpu_matches
			&& ceiling(&root, &current, "memory.max")? == Some(memory)
			&& ceiling(&root, &current, "pids.max")? == Some(host),
		"observed cgroup limits differ from execution profile"
	);
	let mut out = json!({"cpu":cpu,"memory_bytes":memory,"host_tasks":host,"swap_bytes":0});
	if v2 {
		let scratch = number(&storage(&pod, None)?, "capacity_bytes")?;
		ensure!(
			scratch <= number(binding, "capacity_bytes")?,
			"scratch capacity not enforced"
		);
		out["scratch_capacity_bytes"] = json!(scratch);
		if let Some(guest) = guest {
			out["guest_processes"] = json!(guest);
			binding["guest_processes"] = json!(guest);
		}
		if let Ok((identity, count)) = counter(&current) {
			binding["pid_counter"] =
				if previous["pod_uid"] == pod && previous["pid_counter"]["identity"] == identity {
					previous["pid_counter"].clone()
				} else {
					json!({"directory":current.strip_prefix(&root)?,"identity":identity,"count":count})
				};
		}
	} else {
		// SAFETY: sysconf takes a constant selector and no pointers.
		let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })?;
		ensure!(page > 0, "invalid page size");
		for (name, key) in [("work", "working_bytes"), ("temp", "temporary_bytes")] {
			let path = pods()
				.join(&pod)
				.join("volumes/kubernetes.io~empty-dir")
				.join(name);
			let size = capacity(&unix::fstatvfs(guard::directory(&path)?)?)?;
			ensure!(
				number(binding, key)?.div_ceil(page).checked_mul(page) == Some(size),
				"filesystem capacity mismatch"
			);
			out[key] = json!(size);
		}
		out["processes"] = json!(number(binding, "processes")?);
	}
	Ok(out)
}

#[cfg(test)]
mod tests {
	use super::*;

	const POD: &str = "0a7d80b4-a97f-4f39-8d91-4b54bbd5d36b";

	#[test]
	fn task_budget_accounts_for_ancestors_and_runtime_overhead() -> Result<()> {
		// One node can yield guest ceilings on either side of 4096.
		let on_node = |gib: u64, cap| derived(gib << 30, 8 << 30, 65_660, 100_000, cap);
		assert_eq!(on_node(1, u64::MAX)?, (7_386, 2_440));
		assert_eq!(on_node(2, u64::MAX)?, (14_773, 4_903));
		assert_eq!(on_node(2, 512)?, (512, 149));
		assert_eq!(derived(100, 200, 1000, 800, 1000)?, (360, 98));
		assert_eq!(derived(100, 200, 1000, 800, 67)?, (67, 1));
		assert!(derived(100, 200, 1000, 800, 66).is_err());
		assert!(derived(201, 200, 1000, 800, 1000).is_err());
		Ok(())
	}

	#[test]
	fn effective_ceilings_include_parents_and_compare_cpu_as_ratios() -> Result<()> {
		let temp = tempfile::tempdir()?;
		let root = temp.path();
		let scope = root.join("scope");
		fs::create_dir(&scope)?;
		fs::write(root.join("cpu.max"), "150000 100000")?;
		fs::write(scope.join("cpu.max"), "20000 10000")?;
		fs::write(root.join("pids.max"), "80")?;
		fs::write(scope.join("pids.max"), "max")?;
		assert_eq!(cpu_limit(root, &scope)?, (150000, 100000));
		assert_eq!(ceiling(root, &scope, "pids.max")?, Some(80));
		Ok(())
	}

	#[test]
	fn usage_requires_matching_pod_and_cpu_accounting() -> Result<()> {
		let temp = tempfile::tempdir()?;
		for name in [
			format!("pod{POD}"),
			format!("kubepods-pod{}.slice", POD.replace('-', "_")),
		] {
			let parent = temp.path().join(name);
			let scope = parent.join("scope");
			fs::create_dir_all(&scope)?;
			fs::write(parent.join("memory.current"), "123")?;
			fs::write(parent.join("memory.max"), "max")?;
			fs::write(parent.join("cpu.stat"), "usage_usec 456\nuser_usec 5")?;
			let out = pod_usage(temp.path(), &scope, POD)?;
			assert_eq!(out["cpu_usage_usec"], 456);
			assert_eq!(out["memory_peak_bytes"], 123);
			assert_eq!(out.get("memory_limit_bytes"), Some(&V::Null));
			assert!(pod_usage(temp.path(), &scope, "other").is_err());
			fs::write(parent.join("cpu.stat"), "user_usec 5")?;
			assert!(pod_usage(temp.path(), &scope, POD).is_err());
		}
		Ok(())
	}

	#[test]
	fn scratch_requires_one_real_mount_directory() -> Result<()> {
		let temp = tempfile::tempdir()?;
		let pods = temp.path().canonicalize()?;
		let csi = pods.join(POD).join("volumes/kubernetes.io~csi");
		let mount = csi.join("pvc-a/mount");
		fs::create_dir_all(&mount)?;
		assert_eq!(volume(&pods, POD)?.1, "pvc-a");
		fs::create_dir_all(csi.join("pvc-b/mount"))?;
		assert!(volume(&pods, POD).is_err());
		fs::remove_dir_all(csi.join("pvc-b"))?;
		fs::remove_dir(&mount)?;
		std::os::unix::fs::symlink(&pods, &mount)?;
		assert!(volume(&pods, POD).is_err());
		Ok(())
	}
}
