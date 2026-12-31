use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use host::{Execution, Runsc, v2};

const INLINE_DELETE_TIMEOUT_SECS: u64 = 5;

pub fn watching() -> Result<()> {
	let f = OpenOptions::new()
		.append(true)
		.custom_flags(libc::O_NOFOLLOW)
		.open(root().join("watch.lock"))?;
	ensure!(
		matches!(f.try_lock(), Err(fs::TryLockError::WouldBlock)),
		"node watchdog unavailable"
	);
	Ok(())
}
pub fn directory(path: &Path) -> Result<File> {
	let mut f = File::open("/")?;
	ensure!(path.is_absolute(), "absolute path required");
	for c in path.components() {
		match c {
			std::path::Component::RootDir => continue,
			std::path::Component::Normal(name) => f = child(&f, name, true)?,
			_ => bail!("unsafe path"),
		}
	}
	Ok(f)
}
fn child(dir: &File, name: &std::ffi::OsStr, is_dir: bool) -> Result<File> {
	let flags = OFlags::NOFOLLOW
		| OFlags::CLOEXEC
		| OFlags::RDONLY
		| if is_dir {
			OFlags::DIRECTORY
		} else {
			OFlags::NONBLOCK
		};
	let f: File = unix::openat(dir, name, flags, Mode::empty())
		.map_err(io::Error::from)?
		.into();
	if !is_dir {
		let m = f.metadata()?;
		ensure!(m.is_file() && m.nlink() == 1, "unsafe file type")
	}
	Ok(f)
}
fn volume(pod: &str, name: &str) -> Result<File> {
	directory(
		&pods()
			.join(pod)
			.join("volumes/kubernetes.io~empty-dir")
			.join(name),
	)
}
fn read(mut dir: File, path: &str, offset: u64, size: u64) -> Result<Vec<u8>> {
	ensure!(path.len() <= 1024, "path budget");
	let mut parts = relative(path)?.split('/').peekable();
	while let Some(part) = parts.next() {
		dir = child(&dir, part.as_ref(), parts.peek().is_some())?
	}
	dir.seek(SeekFrom::Start(offset))?;
	let mut data = vec![];
	dir.take(size).read_to_end(&mut data)?;
	Ok(data)
}
fn publish(dir: &File, name: &str, data: &[u8], cell: bool) -> Result<()> {
	let pending = format!("{name}.pending");
	let _ = unix::unlinkat(dir, &pending, unix::AtFlags::empty());
	let mut f: File = unix::openat(
		dir,
		&pending,
		OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
		Mode::from_raw_mode(0o600),
	)?
	.into();
	if cell {
		owner(&f)?
	} else {
		f.set_permissions(fs::Permissions::from_mode(0o644))?
	}
	f.write_all(data)?;
	f.sync_all()?;
	unix::renameat(dir, &pending, dir, name)?;
	dir.sync_all()?;
	Ok(())
}
fn owner(f: &File) -> Result<()> {
	unix::fchown(
		f,
		Some(unix::Uid::from_raw(10000)),
		Some(unix::Gid::from_raw(10000)),
	)?;
	Ok(())
}
fn result(pod: &str, r: &V) -> Result<V> {
	let op = uuid(field(r, "operation_id")?)?;
	let data = read(
		volume(pod, "control-temp")?,
		&format!("cells/{op}.result"),
		0,
		(24 << 20) + 1,
	)?;
	ensure!(data.len() <= 24 << 20, "result budget");
	Ok(serde_json::from_slice(&data)?)
}
fn binding(r: &V, state: &V) -> Result<V> {
	let mut b = r.clone();
	b.as_object_mut().context("request")?.retain(|k, _| {
		matches!(
			k.as_str(),
			"area_id"
				| "pod_uid" | "container_id"
				| "image" | "epoch"
				| "action" | "protocol"
				| "pod_name" | "container_name"
				| "operation_id"
				| "digest" | "seconds"
				| "idle_seconds"
				| "memory_bytes"
				| "cpu" | "cpu_millis"
				| "capacity_bytes"
				| "node_allocatable_bytes"
				| "host_tasks"
				| "processes"
				| "working_bytes"
				| "temporary_bytes"
		)
	});
	b["native_cleanup_root"] = json!(host::runtime());
	b["native_cleanup_namespace"] = json!(host::namespace());
	if let Some(pid) = state["pid"].as_u64().filter(|p| *p > 1) {
		b["sentry_pid"] = json!(pid);
		b["sentry_start"] = json!(host::identity(pid)?.0)
	}
	b["frozen"] = json!(false);
	b["deadline"] = V::Null;
	Ok(b)
}
pub fn same(a: &V, b: &V) -> bool {
	["container_id", "pod_uid", "area_id", "epoch", "image"]
		.iter()
		.all(|k| a[*k] == b[*k])
}
fn stopped(path: &Path, b: &mut V) -> Result<()> {
	b["terminated"] = json!(true);
	if b.get("terminated_at").and_then(V::as_f64).is_none() {
		b["terminated_at"] = json!(now());
	}
	b["frozen"] = json!(false);
	b["deadline"] = V::Null;
	save(path, b)?;
	if let Err(e) = watch::handoff(path, b) {
		eprintln!("native cleanup handoff pending: {e}")
	}
	Ok(())
}
fn proof(r: &V, b: &V, status: bool) -> V {
	let mut out = json!({"termination_confirmed":true});
	if status {
		out["status"] = json!("stopped")
	}
	if r["operation_id"] == b["cell_operation_id"] && b["cell_deadline_expired"].is_boolean() {
		out["deadline_expired"] = b["cell_deadline_expired"].clone()
	}
	if b["host_task_limit"] == true {
		out["host_task_limit"] = json!(true)
	}
	out
}
/// Try to delete the runtime of a terminated sandbox now. The watchdog passes a
/// `snapshot` and leaves this to the cleanup thread: its one loop checks every
/// sandbox's deadline and must not wait for a slow runtime.
fn delete_inline(x: &Execution<'_>, b: &V, snapshot: Option<&V>) {
	if snapshot.is_none()
		&& let Err(e) = watch::try_delete_queued(x, b, INLINE_DELETE_TIMEOUT_SECS)
	{
		eprintln!("runtime cleanup left to the watchdog: {e}")
	}
}
fn is_outdated(snapshot: Option<&V>, current: &V) -> bool {
	snapshot.is_some_and(|seen| seen != current)
}
pub fn handle(r: &V, snapshot: Option<&V>) -> Result<V> {
	let x = Execution::new(r)?;
	let op = field(r, "action")?;
	ensure!(ACTIONS.contains(&op), "unsupported action");
	if op.starts_with("v2_") {
		ensure!(v2(r), "Execution Pod protocol required")
	}
	private(&root())?;
	let _container = lock(&root().join(format!("{}.container.lock", x.cid)), true)?;
	let area_lock = lock(&root().join(format!("{}.lock", x.area)), true)?;
	let path = root().join(format!("{}.json", x.area));
	let mut prev = optional(load(&path))?.unwrap_or_default();
	// The Runner or the PID counter wrote the record after the watchdog had read it. Nothing may be
	// done by the old one, and the watchdog reads the new one at its next tick.
	if is_outdated(snapshot, &prev) {
		return Ok(json!({"status":"changed"}));
	}
	let bound = same(&prev, r);
	let terminal = prev["terminated"] == true || host::gone(&prev)?;
	if bound
		&& v2(r)
		&& op == "terminate"
		&& v2(&prev)
		&& prev["pod_name"] == r["pod_name"]
		&& prev["sentry_start"].is_string()
		&& prev["sentry_pid"].is_u64()
	{
		if !terminal {
			host::kill(
				number(&prev, "sentry_pid")?,
				field(&prev, "sentry_start")?,
				true,
			)?
		} else if prev["terminated"] != true
			&& let Some(t) = prev["pid_counter"]["last_rejection"].as_f64()
		{
			prev["host_task_limit"] = json!((0.0..=2.0).contains(&(now() - t)))
		}
		stopped(&path, &mut prev)?;
		drop(area_lock);
		delete_inline(&x, &prev, snapshot);
		return Ok(proof(r, &prev, false));
	}
	if terminal {
		ensure!(
			bound || prev["container_id"] != x.cid,
			"terminated execution cannot be reused"
		);
		if prev["terminated"] != true {
			if prev["action"] == "cell" && prev["deadline"].as_f64().is_some_and(|d| now() < d) {
				prev["cell_operation_id"] = prev["operation_id"].clone();
				prev["cell_deadline_expired"] = json!(false)
			}
			stopped(&path, &mut prev)?
		}
		if let Err(e) = watch::handoff(&path, &mut prev)
			&& !bound
		{
			return Err(e);
		}
		if bound {
			match op {
				"terminate" => {
					drop(area_lock);
					delete_inline(&x, &prev, snapshot);
					return Ok(proof(r, &prev, true));
				}
				"status" | "cell_status" => return Ok(proof(r, &prev, true)),
				"delete" => {
					drop(area_lock);
					watch::delete_and_dequeue(&x, &prev, 15)?;
					return Ok(proof(r, &prev, true));
				}
				"read" | "logs" => {}
				_ => bail!("sandbox terminated; reset required"),
			}
		}
	}
	let state = if terminal && bound {
		json!({"status":"stopped"})
	} else {
		x.validate()?
	};
	let transition = v2(r)
		&& op == "v2_limits"
		&& v2(&prev)
		&& prev["pod_uid"] == r["pod_uid"]
		&& prev["pod_name"] == r["pod_name"]
		&& prev["epoch"] == r["epoch"]
		&& prev["sentry_pid"].is_u64()
		&& prev["sentry_pid"] == state["pid"]
		&& r["container_name"] == "execution";
	if !prev.is_null() {
		ensure!(
			terminal || bound || transition || !v2(&prev) || !v2(r),
			"stale binding: previous execution sentry is still live"
		);
		ensure!(
			number(r, "epoch")? > number(&prev, "epoch")?
				|| r["epoch"] == prev["epoch"] && (bound || transition),
			"stale execution epoch"
		)
	}
	let status = field(&state, "status")?;
	let pod = x.pod;
	match op {
		"validate" | "status" => {
			Ok(json!({"status":status,"termination_confirmed":status=="stopped"}))
		}
		"pause" | "freeze" => {
			if status == "running" {
				x.runsc(Runsc::Pause)?;
			}
			let s = x.state()?;
			ensure!(
				matches!(s["status"].as_str(), Some("paused" | "stopped")),
				"writer freeze unconfirmed"
			);
			let mut b = binding(r, &s)?;
			b["frozen"] = json!(true);
			b["deadline"] =
				json!(now() + r["idle_seconds"].as_u64().unwrap_or(1800).min(1800) as f64);
			save(&path, &b)?;
			Ok(
				json!({"writer_frozen":s["status"]=="paused","termination_confirmed":s["status"]=="stopped","container_id":x.cid,"pod_uid":pod}),
			)
		}
		"resume" => {
			ensure!(
				bound && prev["frozen"] == true && status == "paused",
				"verified frozen binding required"
			);
			x.runsc(Runsc::Resume)?;
			ensure!(x.state()?["status"] == "running", "resume unconfirmed");
			save(&path, &binding(r, &state)?)?;
			Ok(json!({"status":"running"}))
		}
		"terminate" | "delete" => {
			let requested = now();
			let live = matches!(status, "running" | "paused");
			ensure!(
				live || status == "stopped",
				"physical writer stop unconfirmed"
			);
			let mut b = binding(r, if live { &state } else { &V::Null })?;
			if live {
				let pid = number(&b, "sentry_pid")?;
				if bound && prev["sentry_start"].is_string() {
					ensure!(
						prev["sentry_pid"] == pid && prev["sentry_start"] == b["sentry_start"],
						"sentry changed"
					)
				}
				host::kill(pid, field(&b, "sentry_start")?, true)?
			}
			if bound
				&& prev["action"] == "cell"
				&& let Some(deadline) = prev["deadline"].as_f64()
				&& (live || requested < deadline)
			{
				b["cell_operation_id"] = prev["operation_id"].clone();
				b["cell_deadline_expired"] = json!(
					live && requested >= deadline
						&& !result(pod, &prev)
							.is_ok_and(|v| v["status"] == "completed" || v["status"] == "failed")
				)
			}
			stopped(&path, &mut b)?;
			drop(area_lock);
			if op == "delete" {
				watch::delete_and_dequeue(&x, &b, 15)?;
			} else {
				delete_inline(&x, &b, snapshot);
			}
			Ok(proof(r, &b, false))
		}
		"cell" => {
			watching()?;
			let id = uuid(field(r, "operation_id")?)?;
			ensure!(
				field(r, "code")?.len() <= 65536
					&& number(r, "seconds")? <= 600
					&& r.get("digest").is_some(),
				"cell budget"
			);
			let control = volume(pod, "control-temp")?;
			match unix::mkdirat(&control, "cells", Mode::from_raw_mode(0o700)) {
				Ok(()) | Err(rustix::io::Errno::EXIST) => {}
				Err(e) => return Err(e.into()),
			}
			let dir = child(&control, "cells".as_ref(), true)?;
			owner(&dir)?;
			let cell = json!({"operation_id":id,"code":r["code"],"digest":r["digest"]});
			let name = format!("{id}.input");
			if let Some(existing) = optional(read(dir.try_clone()?, &name, 0, 1 << 20))? {
				ensure!(
					serde_json::from_slice::<V>(&existing)? == cell,
					"cell identity changed"
				)
			} else {
				let mut b = binding(r, &state)?;
				b["deadline"] = json!(now() + number(r, "seconds")? as f64);
				save(&path, &b)?;
				publish(&dir, &name, &serde_json::to_vec(&cell)?, true)?;
				if status == "paused" {
					x.runsc(Runsc::Resume)?;
				}
			}
			Ok(json!({"accepted":true}))
		}
		"cell_status" if status == "stopped" => {
			Ok(json!({"status":"stopped","termination_confirmed":true}))
		}
		"cell_status" => Ok(optional(result(pod, r))?.unwrap_or(json!({"status":"running"}))),
		"logs" | "read" => {
			ensure!(
				matches!(status, "paused" | "stopped"),
				"verified frozen writer required"
			);
			if op == "logs" {
				let data = optional(read(volume(pod, "control-temp")?, "output.bin", 0, 8 << 20))?
					.unwrap_or_default();
				Ok(json!({"stdout":STANDARD.encode(data),"truncated":true}))
			} else {
				let data = read(
					volume(pod, "work")?,
					field(r, "path")?,
					r["offset"].as_u64().context("offset")?,
					4194304,
				)?;
				Ok(json!({"data":STANDARD.encode(data)}))
			}
		}
		"v2_storage_usage" => {
			ensure!(
				matches!(status, "running" | "paused"),
				"live Execution Pod required"
			);
			evidence::storage(pod, Some(field(r, "volume_name")?))
		}
		"v2_usage" => evidence::usage(number(&state, "pid")?, pod),
		"limits" | "v2_limits" => {
			let mut b = binding(r, &state)?;
			let out = evidence::limits(&mut b, &prev)?;
			save(&path, &b)?;
			Ok(out)
		}
		_ => {
			ensure!(
				bound
					&& v2(&prev) && prev["sentry_pid"].is_u64()
					&& prev["sentry_pid"] == state["pid"]
					&& prev["pod_name"] == r["pod_name"],
				"verified Execution Pod binding required"
			);
			if op == "v2_ready" {
				ensure!(
					prev["container_name"] == "helpers" && status == "running",
					"helper required"
				);
				let limit = number(&prev, "guest_processes")?;
				ensure!(
					number(r, "guest_processes")? == limit,
					"guest limit mismatch"
				);
				publish(
					&volume(pod, "helpers")?,
					".guard-ready",
					limit.to_string().as_bytes(),
					false,
				)?;
				Ok(json!({"ready":true}))
			} else {
				network::handle(r, &path, &mut prev)
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_an_unchanged_snapshot_is_acted_on() {
		let seen = json!({"epoch":1,"deadline":5.0});
		assert!(!is_outdated(Some(&seen), &seen));
		assert!(is_outdated(Some(&seen), &json!({"epoch":1,"deadline":9.0})));
		assert!(is_outdated(Some(&seen), &V::Null), "the record is gone");
		assert!(!is_outdated(None, &seen), "a request has no snapshot");
	}
}
