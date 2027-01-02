use super::*;
use std::{
	os::unix::process::CommandExt,
	process::Command,
	sync::atomic::{AtomicBool, Ordering},
};
pub(crate) mod guest;
pub(crate) mod layer;
mod observer;
mod probe;
const V: &str = "/scratch-system";
const ROOT: &str = "/scratch-system/image-root/rootfs";
const BINDING: &str = "/scratch-system/operations/.task-placement";
const READY: &str = "/scratch-system/operations/.bootstrap-ready";
static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: i32) {
	STOP.store(true, Ordering::Relaxed)
}
fn uid() -> Result<String> {
	let id = env::var("AIDASH_POD_UID")?;
	ensure!(!id.is_empty() && id.len() <= 256, "invalid Pod UID");
	Ok(id)
}
fn value(path: &str) -> Result<Value> {
	Ok(serde_json::from_slice(&read(Path::new(path))?)?)
}
fn claim(s: &str) -> Result<()> {
	let b: Value = serde_json::from_str(s)?;
	let expected: Value = serde_json::from_str(&env::var("AIDASH_POD_PLACEMENT")?)?;
	ensure!(
		expected
			.as_object()
			.context("invalid placement")?
			.iter()
			.all(|(k, v)| b.get(k) == Some(v))
			&& b["task_id"].as_str().is_some_and(|v| !v.is_empty())
			&& !matches!(b["task_generation"], Value::Null | Value::Bool(false))
			&& b["task_generation"] != 0
			&& b["task_generation"] != "",
		"invalid generation"
	);
	let path = Path::new(BINDING);
	let parent = path.parent().unwrap();
	directory(parent)?;
	let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
	tmp.write_all(s.as_bytes())?;
	tmp.as_file().sync_all()?;
	if let Err(e) = fs::hard_link(tmp.path(), path) {
		ensure!(
			e.kind() == io::ErrorKind::AlreadyExists && value(BINDING)? == b,
			"Task Pod already claimed"
		)
	}
	File::open(parent)?.sync_all()?;
	Ok(())
}
fn remove(p: &Path) -> Result<()> {
	match fs::remove_file(p) {
		Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
		_ => Ok(()),
	}
}
struct Bootstrap {
	// This lease belongs to PID 1, including the entire reap loop.
	_lease: OwnedFd,
}
impl Bootstrap {
	fn serve(self, limit: u64) -> Result<()> {
		let state = Path::new(V);
		remove(&state.join("change-tracker.json"))?;
		std::thread::spawn(move || observer::serve(state, Path::new(ROOT), limit));
		atomic(Path::new(READY), 0o600, uid()?.as_bytes())?;
		loop {
			while unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } > 0 {}
			if STOP.load(Ordering::Relaxed) {
				break;
			}
			sleep(Duration::from_millis(100));
		}
		remove(Path::new(READY))?;
		remove(&state.join("change-tracker.json"))
	}
}
fn bootstrap() -> Result<()> {
	ensure!(
		unsafe { libc::signal(libc::SIGTERM, stop as *const () as usize) } != libc::SIG_ERR,
		"signal setup failed"
	);
	uid()?;
	let state = Path::new(V);
	let pid1 = Bootstrap {
		_lease: checkpoint::lease(state, false)?,
	};
	mkdir(&state.join("operations"))?;
	remove(Path::new(READY))?;
	let n = guest::ceiling()?;
	guest::restrict(n)?;
	let output = state.join("operation-output");
	if let Ok(m) = output.symlink_metadata() {
		if m.is_dir() {
			fs::remove_dir_all(&output)?
		} else {
			remove(&output)?
		}
	}
	mkdir(&output)?;
	fs::set_permissions(output, fs::Permissions::from_mode(0o700))?;
	crate::delegated::ensure_delegated_dir(&state.join("acp-stage"))?;
	crate::delegated::ensure_delegated_dir(&state.join("acp-stage").join("manifests"))?;
	if Path::new("/run/aidash-acp-stage").try_exists()? {
		crate::delegated::ensure_delegated_dir(Path::new("/run/aidash-acp-stage"))?;
		crate::delegated::ensure_delegated_dir(Path::new("/run/aidash-acp-stage/manifests"))?;
	}
	if Path::new(crate::delegated::DELEGATED_EXEC_DIR).try_exists()? {
		crate::delegated::ensure_delegated_dir(Path::new(crate::delegated::DELEGATED_EXEC_DIR))?;
		crate::delegated::cleanup_exec_dir();
	}
	if env::var_os("AIDASH_POD_PLACEMENT").is_some() {
		while !Path::new(BINDING).try_exists()? {
			if STOP.load(Ordering::Relaxed) {
				return Ok(());
			}
			sleep(Duration::from_millis(100))
		}
		layer::overlay(state, &value(BINDING)?)?;
	} else {
		layer::initialize(state)?;
	}
	layer::runtime(Path::new(ROOT))?;
	pid1.serve(n)
}
pub fn run(args: &[&str]) -> Result<()> {
	match args {
		["probe", args @ ..] => return probe::run(args),
		["guest-exec", args @ ..] => return guest::exec(args),
		["image-environment"] => {
			let vars = env::vars()
				.filter(|(k, _)| {
					!k.starts_with("AIDASH_") && !k.starts_with("KUBERNETES_") && k != "HOSTNAME"
				})
				.collect::<std::collections::BTreeMap<_, _>>();
			let data = serde_json::to_vec(&vars)?;
			ensure!(data.len() <= 131072, "environment too large");
			atomic(
				Path::new("/run/aidash-image/environment.json"),
				0o600,
				&data[..],
			)?
		}
		["image-status", requested] => {
			let marker = "/scratch-system/image-root/image-identity.json";
			println!(
				"{}",
				json!({"image_changed":!Path::new(marker).try_exists()?||value(marker)?["image"]!=*requested})
			)
		}
		["claim-task", b] => claim(b)?,
		["fenced-exec", b, deadline, cmd, rest @ ..] => {
			ensure!(
				now() < deadline.parse::<u64>()? as f64
					&& serde_json::from_str::<Value>(b)? == value(BINDING)?,
				"stale Task Pod generation"
			);
			if regular(Path::new(BINDING))?.metadata()?.mode() & 0o200 == 0 {
				ensure!(
					matches!(
						rest,
						["files", "read" | "manifest" | "usage", _]
							| ["checkpoint"] | ["scratch-fingerprint" | "scratch-archive", _, _]
							| ["packages", _]
					),
					"Pod suspended"
				);
			}
			return Err(Command::new(cmd).args(rest).exec().into());
		}
		["ready"] => ensure!(read(Path::new(READY))? == uid()?.as_bytes(), "not ready"),
		["bootstrap"] | ["task-layer", "mount"] => bootstrap()?,
		["system-changes"] | ["system-changes", "serve"] => {
			observer::serve(Path::new(V), Path::new(ROOT), guest::ceiling()?)
		}
		_ => bail!("invalid Pod operation"),
	}
	Ok(())
}

/// A runtime exec can have PPID 0, or be launched through trusted exec parents.
fn targets() -> Result<Vec<i32>> {
	let mut processes = std::collections::HashMap::new();
	for entry in fs::read_dir("/proc")? {
		let entry = entry?;
		let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
			continue;
		};
		let stat = match fs::read(entry.path().join("stat")) {
			Err(e)
				if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) =>
			{
				continue;
			}
			result => result?,
		};
		processes.insert(pid, suspension::process(&stat)?);
	}
	let mut current = std::process::id() as i32;
	while current > 1 {
		current = processes
			.remove(&current)
			.context("incomplete exec ancestry")?
			.0;
	}
	Ok(processes
		.into_iter()
		.filter_map(|(pid, (_, zombie))| (pid > 1 && !zombie).then_some(pid))
		.collect())
}

fn clear_preserving(dir: &Path, preserve: &[&Path]) -> Result<()> {
	for entry in fs::read_dir(dir)? {
		let entry = entry?;
		let path = entry.path();
		if preserve.iter().any(|kept| *kept == path) {
			continue;
		}
		if entry.file_type()?.is_dir() {
			fs::remove_dir_all(path)?;
		} else {
			remove(&path)?;
		}
	}
	Ok(())
}

fn terminate(deadline: Instant, scan: impl Fn() -> Result<Vec<i32>>) -> Result<(u32, bool)> {
	let mut killed = std::collections::HashSet::new();
	let mut empty = false;
	while Instant::now() < deadline {
		let targets = scan()?;
		if empty && targets.is_empty() {
			return Ok((killed.len() as u32, Instant::now() < deadline));
		}
		empty = targets.is_empty();
		for signal in [libc::SIGSTOP, libc::SIGKILL] {
			for &pid in &targets {
				ensure!(pid > 1, "invalid target");
				if unsafe { libc::kill(pid, signal) } == 0 && signal == libc::SIGKILL {
					killed.insert(pid);
				}
			}
		}
		sleep(Duration::from_millis(20));
	}
	Ok((killed.len() as u32, false))
}

pub fn terminate_all() -> Result<()> {
	ensure!(read(Path::new(READY))? == uid()?.as_bytes(), "not ready");
	let binding = Path::new(BINDING);
	regular(binding)?.set_permissions(fs::Permissions::from_mode(0o400))?;
	// Immediately unlink the delegated exec socket and turn token so no new
	// delegated processes can start while processes are being terminated (ADR 0298).
	crate::delegated::cleanup_exec_dir();
	// The read-only binding also fences execs already sent by a previous Runner.
	let (terminated, confirmed) = terminate(Instant::now() + Duration::from_secs(10), targets)?;
	if confirmed {
		// Remove any Aidash-staged ACP Skills from `/work` and unpublished private staging dirs
		// before clearing operation manifests, preserving any remaining/corrupt staged exclusion
		// manifests while clearing `/dev/shm` with ZERO exceptions (ADR 0295 H7, M-R4-02,
		// H-R5-02, M-R5-03).
		crate::scratch::cleanup_all_staged(&operations::base().join("scratch"));
		crate::scratch::cleanup_stage_root();
		clear_preserving(Path::new("/dev/shm"), &[])?;
		let staged = crate::scratch::staged_dir();
		clear_preserving(
			binding.parent().unwrap(),
			&[binding, Path::new(READY), staged.as_path()],
		)?;
	}
	println!("{}", json!({"terminated":terminated,"confirmed":confirmed}));
	Ok(())
}

pub fn rebind(old: &str, new: &str) -> Result<()> {
	let binding = value(BINDING)?;
	ensure!(
		binding == serde_json::from_str::<Value>(old)?,
		"stale binding"
	);
	suspension::validate(binding, &serde_json::from_str(new)?)?;
	ensure!(targets()?.is_empty(), "Pod is busy");
	atomic(Path::new(BINDING), 0o600, new.as_bytes())
}

#[cfg(test)]
mod suspension_tests {
	use super::*;

	// Run this test alone as PID 1 in a disposable container with its own /proc.
	#[test]
	#[ignore = "requires a private Linux PID namespace and disposable /dev/shm"]
	fn terminate_all_kills_a_double_forked_session() -> Result<()> {
		assert_eq!(std::process::id(), 1);
		assert!(targets()?.is_empty());
		fs::create_dir_all(Path::new(BINDING).parent().unwrap())?;
		fs::write(READY, uid()?)?;
		fs::write(BINDING, b"{}")?;

		let (mut reader, writer) = io::pipe()?;
		let fd = writer.as_raw_fd();
		// After fork in the test harness only use async-signal-safe operations.
		let child = unsafe { libc::fork() };
		check(child)?;
		if child == 0 {
			unsafe {
				if libc::setsid() < 0 || libc::fork() != 0 {
					libc::_exit(0);
				}
				libc::signal(libc::SIGTERM, libc::SIG_IGN);
				let pid = libc::getpid();
				libc::write(fd, (&raw const pid).cast(), size_of::<i32>());
				loop {
					libc::pause();
				}
			}
		}
		drop(writer);
		let mut bytes = [0; size_of::<i32>()];
		reader.read_exact(&mut bytes)?;
		let orphan = i32::from_ne_bytes(bytes);
		let mut status = 0;
		check(unsafe { libc::waitpid(child, &mut status, 0) })?;
		assert_eq!(unsafe { libc::getsid(orphan) }, child);
		check(unsafe { libc::kill(orphan, libc::SIGTERM) })?;
		assert_eq!(targets()?, [orphan]);
		terminate_all()?;
		assert!(targets()?.is_empty());
		assert_eq!(
			unsafe { libc::waitpid(orphan, &mut status, libc::WNOHANG) },
			orphan
		);
		assert!(libc::WIFSIGNALED(status));
		assert_eq!(libc::WTERMSIG(status), libc::SIGKILL);
		Ok(())
	}

	#[test]
	fn detached_process_is_killed_and_two_empty_scans_are_required() -> Result<()> {
		let mut child = Command::new("sh")
			.args(["-c", "trap '' TERM; exec sleep 30"])
			.process_group(0)
			.spawn()?;
		let pid = child.id() as i32;
		let scans = std::cell::Cell::new(0);
		let result = terminate(Instant::now() + Duration::from_secs(2), || {
			scans.set(scans.get() + 1);
			Ok(if scans.get() == 2 { vec![pid] } else { vec![] })
		})?;
		assert_eq!(result, (1, true));
		assert_eq!(scans.get(), 4);
		assert!(!child.wait()?.success());
		assert_eq!(terminate(Instant::now(), targets)?, (0, false));
		Ok(())
	}

	#[test]
	fn clear_preserving_keeps_exact_paths_and_clears_dev_shm_acp_staged() -> Result<()> {
		let tmp = tempfile::tempdir()?;
		let ops = tmp.path().join("operations");
		let shm = tmp.path().join("shm");
		let binding = ops.join(".task-placement");
		let ready = ops.join(".bootstrap-ready");
		let staged = ops.join("acp-staged");
		let shm_staged = shm.join("acp-staged");
		let leftover_dir = ops.join("stale-op");
		fs::create_dir_all(&staged)?;
		fs::create_dir_all(&shm_staged)?;
		fs::create_dir_all(&leftover_dir)?;
		fs::write(&binding, b"binding")?;
		fs::write(&ready, b"ready")?;
		fs::write(staged.join("corrupt.json"), b"{bad")?;
		fs::write(shm_staged.join("leaked"), b"secret")?;
		fs::write(leftover_dir.join("out"), b"gone")?;
		fs::write(ops.join("other.json"), b"{}")?;

		// M-R5-03: `/dev/shm` clears EVERY entry including `acp-staged`; `operations` preserves
		// ONLY exact allowlisted paths.
		clear_preserving(&shm, &[])?;
		assert!(!shm_staged.exists(), "/dev/shm/acp-staged must be removed");

		clear_preserving(&ops, &[&binding, &ready, &staged])?;
		assert!(binding.exists());
		assert!(ready.exists());
		assert_eq!(fs::read(staged.join("corrupt.json"))?, b"{bad");
		assert!(!leftover_dir.exists());
		assert!(!ops.join("other.json").exists());
		Ok(())
	}
}
