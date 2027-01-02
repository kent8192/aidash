use aidash_runner_protocol::version::{HelperManifest, HelperProtocolVersion, SemVer};

#[path = "../../../cli.rs"]
mod cli;

const HAS_MANIFEST_COMMAND: bool = true;

fn manifest() -> serde_json::Value {
	serde_json::json!(HelperManifest {
		protocol_version: HelperProtocolVersion(SemVer {
			major: 2,
			minor: 1,
			patch: 0,
		}),
		capabilities: [
			"manifest",
			"packages",
			"scratch-archive",
			"scratch-fingerprint",
			"scratch-restore",
			"prepare",
			"bootstrap",
			"acp-control",
			"guest-exec",
			"guest_exec",
			"rlimit_nproc_lock",
			"isolated_tests_v1",
			"task_layer_v2",
			"checkpoint",
			"system_changes",
			"files",
			"files_v2",
			"mcp_session",
			"network-canary",
			"network_canary",
			"probe",
			"rebind-task",
			"terminate-all",
			"sandbox_v2",
			"stop",
			"stop-command",
			"supervise"
		]
		.map(String::from)
		.into(),
	})
}

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
	env,
	fs::{self, File, OpenOptions},
	io::{self, Read, Write},
	os::fd::{AsRawFd, OwnedFd},
	os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
	path::{Path, PathBuf},
	thread::sleep,
	time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
mod changes;
mod delegated;
mod files;
mod mcp;
mod network;
mod operations;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod package_env;
mod scratch;
mod supervise;

fn pod(expected: &str) -> Result<()> {
	ensure!(
		!expected.is_empty() && env::var("AIDASH_POD_UID")? == expected,
		"Execution Pod identity changed"
	);
	Ok(())
}
fn input(limit: u64) -> Result<Value> {
	let mut bytes = Vec::new();
	io::stdin().take(limit + 1).read_to_end(&mut bytes)?;
	ensure!(bytes.len() as u64 <= limit, "request too large");
	Ok(serde_json::from_slice(&bytes)?)
}

mod checkpoint;
#[cfg(any(test, target_os = "linux"))]
mod filter;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(test, target_os = "linux"))]
mod suspension;

fn check(code: i32) -> io::Result<()> {
	if code < 0 {
		Err(io::Error::last_os_error())
	} else {
		Ok(())
	}
}

fn directory(path: &Path) -> Result<()> {
	ensure!(
		path.is_absolute()
			&& path.parent().is_some()
			&& !path
				.components()
				.any(|part| part == std::path::Component::ParentDir),
		"invalid root"
	);
	for p in path.ancestors().take_while(|p| p.parent().is_some()) {
		ensure!(
			p.symlink_metadata()?.is_dir(),
			"unsafe directory {}",
			p.display()
		);
	}
	Ok(())
}
fn open(path: &Path) -> io::Result<File> {
	File::options()
		.read(true)
		.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
		.open(path)
}
fn regular(path: &Path) -> Result<File> {
	let f = open(path)?;
	ensure!(f.metadata()?.is_file(), "expected regular file");
	Ok(f)
}
#[cfg(any(test, target_os = "linux"))]
fn read(path: &Path) -> Result<Vec<u8>> {
	let mut data = vec![];
	regular(path)?.read_to_end(&mut data)?;
	Ok(data)
}
fn atomic(path: &Path, mode: u32, mut source: impl Read) -> Result<()> {
	let parent = path.parent().context("missing parent")?;
	let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
	io::copy(&mut source, &mut tmp)?;
	tmp.as_file()
		.set_permissions(fs::Permissions::from_mode(mode))?;
	tmp.as_file().sync_all()?;
	tmp.persist(path)?;
	File::open(parent)?.sync_all()?;
	Ok(())
}
fn mkdir(p: &Path) -> Result<()> {
	if let Err(e) = fs::create_dir(p)
		&& e.kind() != io::ErrorKind::AlreadyExists
	{
		return Err(e.into());
	}
	ensure!(
		p.symlink_metadata()?.is_dir(),
		"invalid directory {}",
		p.display()
	);
	Ok(())
}
fn reserve(p: &Path) -> io::Result<()> {
	let f = File::options()
		.write(true)
		.create(true)
		.truncate(false)
		.mode(0o600)
		.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
		.open(p)?;
	let size = 16 << 20;
	#[cfg(target_os = "linux")]
	{
		let rc = unsafe { libc::posix_fallocate(f.as_raw_fd(), 0, size) };
		if rc != 0 {
			return Err(io::Error::from_raw_os_error(rc));
		}
	}
	#[cfg(not(target_os = "linux"))]
	{
		let mut out = &f;
		for _ in 0..size / 65536 {
			out.write_all(&[0; 65536])?
		}
	}
	f.sync_all()
}
fn limit(s: &str) -> Result<u64> {
	let n = s.parse::<u64>()?;
	ensure!(
		s.bytes().all(|b| b.is_ascii_digit()) && (1..=i32::MAX as u64).contains(&n),
		"invalid guard ceiling"
	);
	Ok(n)
}
fn prepare(args: &[&str]) -> Result<()> {
	let (h, v, timeout) = match args {
		[] => (Path::new("/helpers"), Path::new("/scratch-system"), 180),
		["guard-waiting"] => {
			regular(Path::new("/helpers/.guard-waiting"))?;
			return Ok(());
		}
		["guard-ready", n] => {
			limit(n)?;
			return atomic(Path::new("/helpers/.guard-ready"), 0o644, n.as_bytes());
		}
		[h, v, t] => (Path::new(h), Path::new(v), t.parse()?),
		_ => bail!("invalid prepare arguments"),
	};
	directory(h)?;
	directory(v)?;
	atomic(
		&h.join("aidash-pod-helper"),
		0o755,
		File::open(env::current_exe()?)?,
	)?;
	// OCI image volumes may be noexec. Publish the static supervisor through
	// the same read-only executable mount as this helper.
	let acp = Path::new("/opt/aidash-acp/usr/local/bin/aidash-acp");
	if acp.try_exists()? {
		atomic(&h.join("aidash-acp"), 0o755, regular(acp)?)?;
	}
	atomic(
		&h.join("manifest.json"),
		0o644,
		manifest().to_string().as_bytes(),
	)?;
	atomic(&h.join(".guard-waiting"), 0o644, io::empty())?;
	let start = Instant::now();
	let ready = h.join(".guard-ready");
	loop {
		match ready.symlink_metadata() {
			Ok(m) => {
				ensure!(m.is_file(), "invalid guard receipt");
				break;
			}
			Err(e) if e.kind() == io::ErrorKind::NotFound => {
				ensure!(
					start.elapsed() < Duration::from_secs(timeout),
					"guard timeout"
				);
				sleep(Duration::from_millis(50))
			}
			Err(e) => return Err(e.into()),
		}
	}
	// The Runner opens the gate after it confirmed that the mounted volume is the
	// Layer's own. Another volume keeps its files.
	for name in ["scratch", "image-root"] {
		mkdir(&v.join(name))?
	}
	delegated::ensure_delegated_dir(&v.join("acp-stage"))?;
	delegated::ensure_delegated_dir(&v.join("acp-stage").join("manifests"))?;
	if let Err(e) = reserve(&v.join(".space-reserve"))
		&& !matches!(
			e.raw_os_error(),
			Some(libc::ENOSPC | libc::EDQUOT | libc::EOPNOTSUPP | libc::ENOSYS)
		) {
		return Err(e.into());
	}
	Ok(())
}
fn now() -> f64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs_f64()
}
fn run(args: &[&str]) -> Result<()> {
	match args {
		["protocol"] => {
			println!("{}", json!({"version":manifest()["protocol_version"]}));
			Ok(())
		}
		["mcp", a @ ..] => mcp::run(a),
		["files", op, uid] => files::run(op, uid),
		["clear-thread", uid] => files::run("clear_thread", uid),
		["network-canary" | "ingress-listen" | "port-check", ..] => network::run(args),
		["supervise", a @ ..] => supervise::run(a),
		[
			"command-result" | "result" | "results" | "output" | "log" | "running" | "claim"
			| "forget" | "stop" | "stop-command" | "room" | "python-check" | "delegated-ready"
			| "finish-delegated",
			..,
		] => operations::run(args),
		["prepare", rest @ ..] => prepare(rest),
		["checkpoint", rest @ ..] => checkpoint::run(rest),
		[
			"scratch-fingerprint" | "scratch-archive" | "scratch-restore",
			..,
		] => scratch::run(args),
		["packages", root] => scratch::packages(Path::new(root)),
		["changes", offset, size] | ["system-changes", "read", offset, size] => {
			changes::read_chunk(Path::new("/scratch-system"), offset.parse()?, size.parse()?)
		}
		#[cfg(target_os = "linux")]
		["terminate-all"] => linux::terminate_all(),
		#[cfg(target_os = "linux")]
		["rebind-task", old, new] => linux::rebind(old, new),
		#[cfg(target_os = "linux")]
		_ => linux::run(args),
		#[cfg(not(target_os = "linux"))]
		_ => bail!("unknown or Linux-only command"),
	}
}
fn main() -> std::process::ExitCode {
	#[cfg(target_os = "linux")]
	if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
		return std::process::ExitCode::FAILURE;
	}
	let args: Vec<_> = env::args().skip(1).collect();
	if args.is_empty()
		|| matches!(
			args[0].as_str(),
			"--version" | "--capabilities" | "manifest"
		) {
		return cli::run();
	}
	match run(&args.iter().map(String::as_str).collect::<Vec<_>>()) {
		Ok(()) => std::process::ExitCode::SUCCESS,
		Err(e) => {
			if args.first().is_some_and(|s| s == "guest-exec")
				&& args.get(1).is_some_and(|s| s == "investigation")
			{
				// Isolation setup failed. Do not report a test failure or guest paths.
				return std::process::ExitCode::from(125);
			}
			eprintln!("{e:#}");
			std::process::ExitCode::FAILURE
		}
	}
}
#[test]
fn reports_core() {
	cli::check_commands(
		"aidash-pod-helper",
		r#"{"capabilities":["acp-control","bootstrap","checkpoint","files","files_v2","guest-exec","guest_exec","isolated_tests_v1","manifest","mcp_session","network-canary","network_canary","packages","prepare","probe","rebind-task","rlimit_nproc_lock","sandbox_v2","scratch-archive","scratch-fingerprint","scratch-restore","stop","stop-command","supervise","system_changes","task_layer_v2","terminate-all"],"protocol_version":"2.1.0"}"#,
		true,
	)
}

#[test]
fn root_rejects_aliases_and_linked_ancestors() -> Result<()> {
	let tmp = tempfile::tempdir()?;
	let base = tmp.path().canonicalize()?;
	fs::create_dir_all(base.join("real/sub"))?;
	std::os::unix::fs::symlink("real", base.join("link"))?;
	directory(&base.join("real/sub"))?;
	for p in [
		PathBuf::from("/"),
		base.join("link"),
		base.join("link/sub"),
		base.join("real/.."),
	] {
		assert!(directory(&p).is_err())
	}
	Ok(())
}
