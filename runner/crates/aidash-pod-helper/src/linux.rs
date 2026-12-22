use super::*;
use std::{
	os::unix::process::CommandExt,
	process::Command,
	sync::atomic::{AtomicBool, Ordering},
};
pub(crate) mod guest;
mod layer;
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
