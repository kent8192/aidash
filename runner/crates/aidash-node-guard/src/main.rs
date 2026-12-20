use aidash_runner_protocol::version::{NodeGuardManifest, NodeGuardProtocolVersion, SemVer};
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{self as unix, Mode, OFlags};
use serde_json::{Value as V, json};
use std::{
	env,
	fs::{self, File, OpenOptions},
	io::{self, Read, Seek, SeekFrom, Write},
	os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
	path::{Path, PathBuf},
	process::{Command, ExitCode, Stdio},
	thread,
	time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use wait_timeout::ChildExt;
mod cache;
mod evidence;
mod guard;
mod host;
mod installer;
mod network;
mod watch;

const ACTIONS: &[&str] = &[
	"validate",
	"pause",
	"resume",
	"delete",
	"freeze",
	"status",
	"terminate",
	"cell",
	"cell_status",
	"read",
	"logs",
	"limits",
	"v2_limits",
	"v2_ready",
	"v2_usage",
	"v2_storage_usage",
	"v2_network_start",
	"v2_network_seen",
	"v2_network_stop",
	"v2_network_reach",
	"v2_network_udp_control",
];
fn manifest() -> V {
	let mut m = json!(NodeGuardManifest {
		protocol_version: NodeGuardProtocolVersion(SemVer {
			major: 1,
			minor: 0,
			patch: 0
		}),
		capabilities: ACTIONS
			.iter()
			.copied()
			.chain(["node-cache", "gvisor-installer", "watch"])
			.map(String::from)
			.collect()
	});
	m["guard_generation"] = json!(1);
	m["supported_actions"] = json!(ACTIONS);
	m["evidence_schema_version"] = json!(1);
	m
}
fn setting(key: &str, default: &str) -> String {
	env::var(key).unwrap_or_else(|_| default.into())
}
fn root() -> PathBuf {
	setting("AIDASH_GUARD_STATE", "/var/lib/aidash-node-guard").into()
}
fn pods() -> PathBuf {
	setting("AIDASH_KUBELET_PODS", "/var/lib/kubelet/pods").into()
}
fn now() -> f64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs_f64()
}
fn field<'a>(v: &'a V, k: &str) -> Result<&'a str> {
	v[k].as_str().with_context(|| format!("invalid {k}"))
}
fn number(v: &V, k: &str) -> Result<u64> {
	v[k].as_u64()
		.filter(|n| *n > 0)
		.with_context(|| format!("invalid {k}"))
}
fn uuid(s: &str) -> Result<&str> {
	ensure!(uuid::Uuid::parse_str(s)?.to_string() == s, "invalid UUID");
	Ok(s)
}
fn digest(s: &str) -> Result<&str> {
	ensure!(
		s.len() == 64
			&& s.bytes()
				.all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
		"invalid digest or container ID"
	);
	Ok(s)
}
fn relative(s: &str) -> Result<&str> {
	ensure!(
		!s.contains('\\')
			&& !s.chars().any(char::is_control)
			&& s.split('/').all(|x| !matches!(x, "" | "." | "..")),
		"unsafe path"
	);
	Ok(s)
}
fn private(p: &Path) -> Result<()> {
	fs::DirBuilder::new()
		.recursive(true)
		.mode(0o700)
		.create(p)?;
	Ok(())
}
fn lock(p: &Path, wait: bool) -> Result<File> {
	let f = OpenOptions::new()
		.create(true)
		.append(true)
		.mode(0o600)
		.custom_flags(libc::O_NOFOLLOW)
		.open(p)?;
	if wait {
		f.lock()?
	} else {
		f.try_lock().map_err(io::Error::from)?
	}
	Ok(f)
}
fn load(p: &Path) -> Result<V> {
	Ok(serde_json::from_reader(
		OpenOptions::new()
			.read(true)
			.custom_flags(libc::O_NOFOLLOW)
			.open(p)?,
	)?)
}
fn optional<T>(r: Result<T>) -> Result<Option<T>> {
	match r {
		Err(e)
			if e.downcast_ref::<io::Error>()
				.is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
		{
			Ok(None)
		}
		v => v.map(Some),
	}
}
fn save(p: &Path, v: &V) -> Result<()> {
	atomic(p, &serde_json::to_vec(v)?, 0o600)
}
fn atomic(p: &Path, data: &[u8], mode: u32) -> Result<()> {
	let dir = p.parent().context("no parent")?;
	let mut f = tempfile::Builder::new()
		.suffix(".pending")
		.tempfile_in(dir)?;
	f.as_file()
		.set_permissions(fs::Permissions::from_mode(mode))?;
	f.write_all(data)?;
	f.as_file().sync_all()?;
	f.persist(p).map_err(|e| e.error)?;
	File::open(dir)?.sync_all()?;
	Ok(())
}
fn run(cmd: &mut Command, seconds: u64) -> Result<Vec<u8>> {
	let mut out = tempfile::tempfile()?;
	let mut err = tempfile::tempfile()?;
	let mut child = cmd
		.stdin(Stdio::null())
		.stdout(out.try_clone()?)
		.stderr(err.try_clone()?)
		.spawn()?;
	let Some(status) = child.wait_timeout(Duration::from_secs(seconds))? else {
		let _ = child.kill();
		child.wait()?;
		bail!("host command timed out")
	};
	if !status.success() {
		err.rewind()?;
		let mut msg = String::new();
		let _ = err.take(8192).read_to_string(&mut msg);
		if msg.contains("No space left on device") || msg.contains("Disk quota exceeded") {
			return Err(io::Error::from_raw_os_error(libc::ENOSPC).into());
		}
		bail!("host command failed ({status})")
	}
	out.rewind()?;
	ensure!(out.metadata()?.len() <= 32 << 20, "host output budget");
	let mut bytes = vec![];
	out.read_to_end(&mut bytes)?;
	Ok(bytes)
}
fn dispatch(args: &[&str]) -> Result<()> {
	match args {
		["--version"] => println!("aidash-node-guard {}", env!("CARGO_PKG_VERSION")),
		["--capabilities"] => println!("{}", manifest()),
		["watch"] => watch::watch()?,
		["ready"] => guard::watching()?,
		["listen", nonce] => network::listen(nonce)?,
		["node-cache", op] => cache::execute(op)?,
		["gvisor-installer", rest @ ..] => installer::execute(rest)?,
		[] => {
			let mut data = Vec::new();
			io::stdin().take(131073).read_to_end(&mut data)?;
			ensure!(data.len() <= 131072, "control request budget");
			let request: V = serde_json::from_slice(&data)?;
			let response = guard::handle(&request, None).with_context(|| {
				if matches!(request["action"].as_str(), Some("terminate" | "delete")) {
					"termination_unconfirmed"
				} else {
					"guard request failed"
				}
			})?;
			println!("{response}")
		}
		_ => bail!("invalid command"),
	}
	Ok(())
}
fn main() -> ExitCode {
	let args: Vec<_> = env::args().skip(1).collect();
	match dispatch(&args.iter().map(String::as_str).collect::<Vec<_>>()) {
		Ok(()) => ExitCode::SUCCESS,
		Err(e) => {
			if args.is_empty() {
				println!(
					"{}",
					json!({"error":format!("{e:#}").chars().take(500).collect::<String>()})
				)
			} else {
				eprintln!("{e:#}")
			}
			if args.first().is_some_and(|a| a == "node-cache")
				&& e.downcast_ref::<io::Error>()
					.is_some_and(|e| matches!(e.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT)))
			{
				ExitCode::from(75)
			} else {
				ExitCode::FAILURE
			}
		}
	}
}
