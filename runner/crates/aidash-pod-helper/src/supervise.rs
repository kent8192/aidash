use super::*;
use aidash_runner_proof::sign_receipt;
use operations::{base, claim, path, start};
use std::{
	io::BufRead,
	os::unix::process::{CommandExt, ExitStatusExt},
	process::{Command, Stdio},
	sync::atomic::{AtomicBool, Ordering},
};
mod output;
use output::Output;
const FORWARD_GRACE_SECONDS: u64 = 5;
const REQUEST_POLL: Duration = Duration::from_millis(100);
static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: i32) {
	STOP.store(true, Ordering::Relaxed)
}
struct Request<'a> {
	mode: &'a str,
	kind: &'a str,
	id: &'a str,
	run: &'a str,
	cwd: &'a str,
	timeout: Option<Duration>,
	uid: &'a str,
	code: &'a str,
	limit: u64,
	proof: Option<String>,
	proxy: Option<String>,
	inspect_downloads: bool,
	/// The one folder of a command that sees and leaves no other files.
	private_files: Option<&'a str>,
}
fn redirect() -> Result<()> {
	let null = File::options().read(true).write(true).open("/dev/null")?;
	for fd in 0..=2 {
		check(unsafe { libc::dup2(null.as_raw_fd(), fd) })?
	}
	Ok(())
}
fn guest_limit() -> Result<u64> {
	#[cfg(target_os = "linux")]
	{
		let mut r = libc::rlimit {
			rlim_cur: 0,
			rlim_max: 0,
		};
		check(unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut r) })?;
		Ok(filter::clamp(linux::guest::ceiling()?, r.rlim_max))
	}
	#[cfg(not(target_os = "linux"))]
	{
		limit(&env::var("AIDASH_PROCESS_LIMIT")?)
	}
}
fn process_error(v: &mut Value, n: u64, host: bool) {
	let label = if host {
		"Sentry host thread limit (pids.max)"
	} else {
		"Execution Pod process limit"
	};
	v["error_code"] = json!("pod_process_limit");
	v["process_limit"] = json!(n);
	v["message"] = json!(format!(
		"{label} ({n} threads) was reached; all {n} threads are in use. Use fewer simultaneous processes, for example make -j4, or stop a Background process and retry."
	));
}
fn refusal() -> Result<Value> {
	let mut v = json!({"status":"completed","exit_code":1,"output_incomplete":true});
	process_error(&mut v, guest_limit()?, false);
	Ok(v)
}
fn exited_without_reaping(pid: u32) -> bool {
	#[cfg(target_os = "linux")]
	{
		let mut status = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
		let rc = unsafe {
			libc::waitid(
				libc::P_PID,
				pid,
				&mut status,
				libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
			)
		};
		rc < 0 || unsafe { status.si_pid() } != 0
	}
	#[cfg(not(target_os = "linux"))]
	{
		let _ = pid;
		true
	}
}
fn cgroup(root: &Path, guest: u64) -> (bool, Option<u64>) {
	let mut comparable = false;
	for d in [root.to_owned(), root.join("pids")] {
		let read = |k: &str| {
			fs::read_to_string(d.join(k))
				.ok()?
				.trim()
				.parse::<u64>()
				.ok()
		};
		if let (Some(n), Some(max)) = (read("pids.current"), read("pids.max")) {
			if n >= max {
				return (true, Some(max));
			}
			comparable |= max <= guest;
		}
	}
	(comparable, None)
}
fn fork_failure(tail: &[u8]) -> bool {
	regex::bytes::Regex::new(r"(?im-u)^(?:[^\s:][^:\r\n]*:[ \t]+)*(?:(?:cannot|can't) fork(?::[ \t]+(?:resource temporarily unavailable|eagain))?|fork(?: failed)?(?:: retry)?:[ \t]+(?:resource temporarily unavailable|eagain))[ \t\r]*$").unwrap().is_match(tail)
}
fn notify(channel: &mut Option<io::PipeWriter>, v: &Value) {
	if let Some(mut f) = channel.take() {
		let _ = writeln!(f, "{v}");
	}
}
/// A slow stop may publish an interim receipt once. The subreaper must
/// keep ownership until waitpid proves there are no children left.
struct Termination {
	started: Instant,
	reason: &'static str,
	reported: bool,
}

impl Termination {
	fn poll(&mut self, reaped: bool, signalled: bool) -> Option<&'static str> {
		if reaped {
			Some(self.reason)
		} else if !self.reported && (!signalled || self.started.elapsed() >= Duration::from_secs(5))
		{
			self.reported = true;
			Some("termination_unconfirmed")
		} else {
			None
		}
	}
}

#[test]
fn a_slow_stop_is_confirmed_only_after_reaping() {
	for (reason, signalled) in [("timed_out", true), ("stopped", false)] {
		let mut stop = Termination {
			started: Instant::now() - Duration::from_secs(if signalled { 6 } else { 0 }),
			reason,
			reported: false,
		};
		assert_eq!(stop.poll(false, signalled), Some("termination_unconfirmed"));
		assert_eq!(stop.poll(false, true), None);
		assert_eq!(stop.poll(true, true), Some(reason));
	}
}

fn reap() -> bool {
	loop {
		let n = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
		if n <= 0 {
			return n < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD);
		}
	}
}
#[cfg(target_os = "linux")]
fn kill_children() -> Result<()> {
	// Direct children cannot have their PIDs reused until this single-threaded
	// subreaper waits for them. Repeat as detached descendants are adopted.
	for child in fs::read_to_string(format!("/proc/self/task/{}/children", std::process::id()))?
		.split_whitespace()
	{
		let pid = child.parse::<i32>()?;
		ensure!(pid > 1, "invalid child");
		unsafe {
			libc::kill(pid, libc::SIGKILL);
		}
	}
	Ok(())
}
#[cfg(target_os = "linux")]
fn register(req: &Request) -> Result<File> {
	use rustix::net::{
		AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with,
	};
	let mut f = File::from(socket_with(
		AddressFamily::UNIX,
		SocketType::SEQPACKET,
		SocketFlags::CLOEXEC,
		None,
	)?);
	connect(
		&f,
		&SocketAddrUnix::new(base().join("change-observer.sock"))?,
	)?;
	f.write_all(&serde_json::to_vec(&(req.id, req.run))?)?;
	let mut p = libc::pollfd {
		fd: f.as_raw_fd(),
		events: libc::POLLIN,
		revents: 0,
	};
	ensure!(
		unsafe { libc::poll(&mut p, 1, 5000) } == 1,
		"observer timeout"
	);
	let mut b = [0];
	f.read_exact(&mut b)?;
	ensure!(b[0] == b'+', "observer registration lost");
	Ok(f)
}
/// Runs `$1` under Bash, or under `/bin/sh` in an image without it. Agents write
/// Bash, and dash leaves `{a,b}` unexpanded (#1851). The check runs in the guest,
/// because a symlink of the Task Layer resolves differently outside its root.
/// `-p` keeps an image's `BASH_ENV` from running before the command, and still
/// passes the variable on to it.
pub(crate) fn shell_selector(bash: &str) -> String {
	format!(
		r#"if [ -f {bash} ] && [ -x {bash} ]; then exec {bash} -p -c "$1"; fi; exec /bin/sh -c "$1""#
	)
}
impl Request<'_> {
	fn background(&self) -> bool {
		self.kind == "background"
	}
	fn adopt(&self) -> bool {
		self.mode != "investigation" && self.kind == "command" && self.timeout.is_some()
	}
	fn sign(&self, v: &mut Value) {
		v["protocol_version"] = manifest()["protocol_version"].clone();
		if let Some(key) = &self.proof {
			v["auth"] = json!(sign_receipt(v, key.as_bytes()))
		}
	}
	fn persist(&self, id: &str, v: &mut Value) -> Result<()> {
		v["operation_id"] = json!(id);
		v["run_id"] = json!(self.run);
		self.sign(v);
		atomic(&path(id, "json"), 0o600, v.to_string().as_bytes())
	}
	fn acp_control(&self) -> Result<Command> {
		ensure!(
			self.mode == "normal" && self.proof.is_some() && self.private_files.is_none(),
			"invalid ACP supervisor"
		);
		let (harness, url): (String, String) = serde_json::from_str(self.code)?;
		let state = Path::new("/run/aidash-acp").join(self.id);
		fs::create_dir(&state)?;
		let stage_root = crate::scratch::stage_root_dir();
		fs::create_dir_all(&stage_root)?;
		directory(&stage_root)?;
		fs::set_permissions(&stage_root, fs::Permissions::from_mode(0o700))?;
		#[cfg(target_os = "linux")]
		linux::layer::acp_turn()?;
		let mut cmd = Command::new("/.aidash-helpers/aidash-acp");
		cmd.arg("control")
			.env_clear()
			.current_dir(&state)
			.env("TMPDIR", &state)
			.env("AIDASH_ACP_HARNESS", harness)
			.env("AIDASH_ACP_CONTROL_URL", url)
			.env("AIDASH_ACP_CONTROL_TOKEN_STDIN", "1")
			.env(
				"AIDASH_ACP_GUEST_EXEC",
				"/.aidash-helpers/aidash-pod-helper",
			)
			.env(
				"AIDASH_ACP_ADAPTERS_DIR",
				"/opt/aidash-acp/opt/aidash/adapters/node_modules/.bin",
			)
			.env("AIDASH_ACP_PROFILE_DIR", "/var/lib/aidash-acp/home")
			.env("AIDASH_ACP_SESSION_DIR", "/var/lib/aidash-acp/session")
			.env("AIDASH_ACP_TEMP_DIR", "/tmp/aidash-acp")
			.env("AIDASH_ACP_CONTEXT_DIR", "/context")
			.env("AIDASH_ACP_STAGE_ROOT", &stage_root)
			.env("AIDASH_ACP_STAGE_WORK_DIR", base().join("scratch"))
			.env(
				"AIDASH_ACP_STAGED_MANIFEST",
				crate::scratch::staged_manifest_path(self.id),
			)
			.stdin(Stdio::piped())
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.process_group(0);
		if let Some(proxy) = &self.proxy {
			cmd.env("AIDASH_ACP_RUN_PROXY", proxy);
		}
		Ok(cmd)
	}
	fn command(&self) -> Result<Command> {
		if self.kind == "acp" {
			return self.acp_control();
		}
		let mut cmd = Command::new(env::current_exe()?);
		cmd.arg("guest-exec");
		if let Some(stage) = self.private_files {
			cmd.args(["--private-files", stage]);
		}
		cmd.args([
			// The rights Docker needs would undo the private mounts.
			if self.private_files.is_some() {
				"normal"
			} else {
				self.mode
			},
			"/scratch-system/image-root/rootfs",
			self.cwd,
			"/bin/sh",
			"-c",
		]);
		if self.kind == "session" {
			cmd.arg(self.code);
		} else {
			cmd.args([&shell_selector("/bin/bash"), "aidash-shell", self.code]);
		}
		for k in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
			cmd.env_remove(k);
			if let Some(p) = &self.proxy {
				cmd.env(k, p);
			}
		}
		if self.inspect_downloads {
			cmd.env("AIDASH_INSPECT_DOWNLOADS", "1");
		} else {
			cmd.env_remove("AIDASH_INSPECT_DOWNLOADS");
		}
		cmd.env_remove("NODE_USE_ENV_PROXY")
			.stdin(Stdio::null())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.process_group(0);
		Ok(cmd)
	}
	fn supervise(&self, channel: &mut Option<io::PipeWriter>) -> Result<Value> {
		#[cfg(target_os = "linux")]
		check(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) })?;
		for sig in [libc::SIGUSR1, libc::SIGTERM] {
			ensure!(
				unsafe { libc::signal(sig, stop as *const () as usize) } != libc::SIG_ERR,
				"signal setup failed"
			)
		}
		ensure!(claim(self.id, None)?, "operation already started");
		let pid = std::process::id();
		let mut marker = json!({"pid":pid,"start_time":start(pid)?,"pod_uid":self.uid});
		let running = path(self.id, "running");
		atomic(&running, 0o600, marker.to_string().as_bytes())?;
		#[cfg(target_os = "linux")]
		let _observer = if self.kind != "session" && self.mode != "investigation" {
			match register(self) {
				Ok(f) => Some(f),
				Err(e) => {
					changes::log(&base(), json!({"gap":e.to_string(),"operation_id":self.id}))?;
					None
				}
			}
		} else {
			None
		};
		if self.proof.is_some() {
			marker["operation_id"] = json!(self.id);
			marker["running_at"] = json!(now());
			self.sign(&mut marker);
			atomic(&running, 0o600, marker.to_string().as_bytes())?
		}
		let mut id = self.id.to_owned();
		let mut result = if path(self.id, "stop").try_exists()?
			|| path(self.id, "stop-command").try_exists()?
			|| STOP.load(Ordering::Relaxed)
		{
			if self.kind == "acp-delegated" {
				crate::delegated::cleanup_exec_dir();
			}
			json!({"status":"stopped","exit_code":null})
		} else if self.kind == "acp-delegated" {
			self.execute_delegated()?
		} else {
			self.execute(&mut id, channel)?
		};
		if matches!(self.kind, "acp" | "acp-delegated") {
			crate::scratch::cleanup_staged_operation(self.id);
		}
		if self.kind == "acp-delegated" {
			crate::delegated::cleanup_exec_dir();
		}
		self.persist(&id, &mut result)?;
		for name in [&id[..], self.id] {
			if let Err(e) = fs::remove_file(path(name, "running"))
				&& e.kind() != io::ErrorKind::NotFound
			{
				return Err(e.into());
			}
		}
		Ok(result)
	}
	fn execute_delegated(&self) -> Result<Value> {
		ensure!(
			self.mode == "normal" && self.proof.is_some() && self.private_files.is_none(),
			"invalid delegated ACP supervisor"
		);
		let stage_root = crate::scratch::stage_root_dir();
		crate::delegated::ensure_delegated_dir(&stage_root)?;
		crate::delegated::ensure_delegated_dir(&crate::scratch::delegated_staged_dir())?;
		let config = crate::delegated::ServerConfig {
			operation_id: self.id.to_owned(),
			rootfs: PathBuf::from("/scratch-system/image-root/rootfs"),
			socket_path: PathBuf::from(aidash_runner_protocol::job::DELEGATED_EXEC_SOCKET_PATH),
			token_path: PathBuf::from(aidash_runner_protocol::job::DELEGATED_EXEC_TOKEN_PATH),
			proxy: self.proxy.clone(),
			inspect_downloads: self.inspect_downloads
				|| env::var("AIDASH_INSPECT_DOWNLOADS").as_deref() == Ok("1"),
			timeout: self.timeout,
			use_guest_exec: true,
			reap_subreaper: true,
			stop_file: path(self.id, "stop"),
			stop_command_file: path(self.id, "stop-command"),
			finish_file: path(self.id, "finish"),
		};
		crate::delegated::run_server(config, &STOP, || {
			let _ = self.persist(self.id, &mut json!({"status":"termination_unconfirmed"}));
		})
	}
	fn execute(&self, id: &mut String, channel: &mut Option<io::PipeWriter>) -> Result<Value> {
		let diagnostic = if self.background() && self.timeout.is_none() {
			Some(guest_limit()?)
		} else {
			None
		};
		let _ = mkdir(&base().join("operation-output"));
		let control = (self.kind == "acp").then(|| secret(4096)).transpose()?;
		let mut child = match self.command()?.spawn() {
			Ok(c) => c,
			Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => return refusal(),
			Err(e) => return Err(e.into()),
		};
		if let Some(token) = control {
			// A closed pipe means control already exited. Reap it below.
			let _ = writeln!(
				child.stdin.take().context("missing control stdin")?,
				"{token}"
			);
		}
		let mut output = match Output::new(self, &mut child) {
			Ok(o) => o,
			Err(e) => {
				let _ = child.kill();
				let _ = child.wait();
				return Err(e);
			}
		};
		if self.background() {
			notify(channel, &json!({"started":true}))
		}
		let started = Instant::now();
		let mut exited = None;
		let mut code = None;
		let mut termination = None;
		let mut evidence = (false, None);
		let request = path(self.id, "stop-command");
		let mut looked = started;
		let mut v = loop {
			let busy = output.drain();
			let stopped = STOP.load(Ordering::Relaxed);
			let mut command_only = self.timeout.is_some_and(|t| started.elapsed() >= t);
			let mut reason = "timed_out";
			if termination.is_none() && looked.elapsed() >= REQUEST_POLL {
				if request.exists() {
					command_only = true;
					reason = "stopped";
				}
				looked = Instant::now();
			}
			// Look for the end of the command after its limit and stop, and before
			// acting on them. Otherwise they could end what it has just left.
			if exited.is_none() && (diagnostic.is_none() || exited_without_reaping(child.id())) {
				// Collect before try_wait releases the failed shell's slot.
				let sample = diagnostic.map(|n| cgroup(Path::new("/sys/fs/cgroup"), n));
				if let Some(status) = child.try_wait()? {
					exited = Some(Instant::now());
					code = status.code().or_else(|| status.signal().map(|n| -n));
					if let Some(s) = sample {
						evidence = s
					}
				}
			}
			// The control process has committed its result. Reap detached
			// harness children without waiting for the rest of the turn timeout.
			if self.kind == "acp" && exited.is_some() && !stopped && !command_only {
				command_only = true;
				reason = "completed";
			}
			// Both end with the command: what it leaves running has no limit.
			command_only &= !(self.adopt() && exited.is_some());
			if termination.is_none() && (stopped || command_only) {
				termination = Some(Termination {
					started: Instant::now(),
					reason: if stopped { "stopped" } else { reason },
					reported: false,
				});
				if exited.is_none() {
					unsafe {
						libc::kill(-(child.id() as i32), libc::SIGKILL);
					}
				}
			}
			if let Some(stop) = &mut termination {
				#[cfg(target_os = "linux")]
				let signalled = kill_children().is_ok();
				#[cfg(not(target_os = "linux"))]
				let signalled = true;
				let reaped = exited.is_some() && reap();
				if let Some(status) = stop.poll(reaped, signalled) {
					if reaped {
						break json!({"status":status,"exit_code":code});
					}
					// Losing the interim receipt must not abandon live children.
					let _ = self.persist(id, &mut json!({"status":status}));
				}
				if stop.reported || !busy {
					sleep(if stop.reported {
						REQUEST_POLL
					} else {
						Duration::from_millis(10)
					});
				}
				continue;
			}
			if let Some(at) = exited {
				if reap() {
					break json!({"status":"completed","exit_code":code});
				}
				if self.adopt() && id == self.id && at.elapsed() >= Duration::from_secs(2) {
					let left = format!("{}.left", self.id);
					ensure!(claim(&left, None)?, "adopted operation already exists");
					for stream in ["stdout", "stderr"] {
						if let Err(e) = fs::hard_link(path(self.id, stream), path(&left, stream))
							&& e.kind() != io::ErrorKind::NotFound
						{
							return Err(e.into());
						}
					}
					atomic(&path(&left,"running"),0o600,json!({"pid":std::process::id(),"start_time":start(std::process::id())?,"pod_uid":self.uid}).to_string().as_bytes())?;
					let mut result =
						json!({"status":"completed","exit_code":code,"left_running":left});
					output.stamp(&mut result, true);
					self.persist(self.id, &mut result)?;
					*id = left;
					output.close_transport()?;
					notify(channel, &result)
				}
			}
			if !busy {
				sleep(Duration::from_millis(10))
			}
		};
		if self.mode == "investigation" {
			v["active_ms"] = json!(started.elapsed().as_millis().max(1) as u64);
			return Ok(v);
		}
		let end = Instant::now() + Duration::from_secs(FORWARD_GRACE_SECONDS);
		while !output.finished() && Instant::now() < end {
			if !output.drain() {
				sleep(Duration::from_millis(5))
			}
		}
		output.stamp(&mut v, false);
		if let Some(guest) = diagnostic
			&& v["status"] == "completed"
			&& code.is_some_and(|n| n > 0)
		{
			if let Some(max) = evidence.1 {
				process_error(&mut v, max, max != guest)
			} else if !evidence.0 && fork_failure(&output.stderr) {
				process_error(&mut v, guest, false)
			}
		}
		Ok(v)
	}
}
fn detached(req: &Request) -> Result<Value> {
	let (reader, writer) = io::pipe()?;
	// Fork only in the single-threaded helper before creating the guest.
	let pid = unsafe { libc::fork() };
	if pid < 0 {
		let e = io::Error::last_os_error();
		if e.raw_os_error() == Some(libc::EAGAIN) {
			return refusal();
		}
		return Err(e.into());
	}
	if pid == 0 {
		drop(reader);
		let mut channel = Some(writer);
		let result = (|| {
			check(unsafe { libc::setsid() })?;
			if req.background() {
				redirect()?
			}
			req.supervise(&mut channel)
		})();
		let v = match result {
			Ok(v) if !req.background() || v["error_code"] == "pod_process_limit" => v,
			_ if req.background() => json!({"started":false}),
			_ => json!({"supervisor_error":true}),
		};
		notify(&mut channel, &v);
		unsafe { libc::_exit(0) }
	}
	drop(writer);
	let mut b = Vec::new();
	reader.take(65537).read_to_end(&mut b)?;
	ensure!(b.len() <= 65536, "supervisor receipt too large");
	let receipt: Value = serde_json::from_slice(&b)?;
	if receipt["started"] != true && receipt["left_running"].is_null() {
		check(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) })?
	}
	ensure!(
		receipt["supervisor_error"] != true,
		"foreground supervisor failed"
	);
	Ok(receipt)
}
fn secret(max: u64) -> Result<String> {
	let mut s = String::new();
	io::stdin().lock().take(max + 1).read_line(&mut s)?;
	ensure!(
		s.is_ascii() && s.trim().len() <= max as usize,
		"invalid supervisor input"
	);
	Ok(s.trim().into())
}
fn key() -> Result<String> {
	let s = secret(64)?;
	ensure!(
		s.len() == 64
			&& s.bytes()
				.all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
		"invalid result nonce"
	);
	Ok(s)
}
pub fn run(args: &[&str]) -> Result<()> {
	let [
		mode @ ("normal" | "docker" | "investigation"),
		kind @ ("command" | "session" | "background" | "acp" | "acp-delegated"),
		id,
		run,
		cwd,
		deadline,
		uid,
		code,
		cap,
		options @ ..,
	] = args
	else {
		bail!("invalid supervisor arguments")
	};
	let (private_files, options) = match options {
		[rest @ .., "private-files", stage] => (Some(*stage), rest),
		_ => (None, options),
	};
	let (inspect_downloads, options) = match options {
		[rest @ .., "inspect-downloads"] => (true, rest),
		_ => (false, options),
	};
	if *mode == "investigation" {
		ensure!(
			private_files.is_none()
				&& *kind == "command"
				&& *cwd == "."
				&& matches!(options, ["proof-stdin"])
				&& deadline
					.parse::<u32>()
					.is_ok_and(|v| (1..=300).contains(&v))
				&& aidash_runner_protocol::TestSuite::ALL
					.iter()
					.any(|suite| suite.command() == *code),
			"invalid isolated test"
		);
	}
	pod(uid)?;
	operations::validate(id)?;
	ensure!(
		!id.ends_with(".left")
			&& !run.is_empty()
			&& code.len() <= 131072
			&& matches!(
				options,
				[] | ["proof-stdin"] | ["proxy-stdin"] | ["proof-stdin", "proxy-stdin"]
			),
		"invalid command"
	);
	let timeout = if *deadline == "background" {
		None
	} else {
		let n = deadline.parse()?;
		ensure!((1..=86400).contains(&n), "invalid command timeout");
		Some(Duration::from_secs(n))
	};
	#[cfg(target_os = "linux")]
	if *mode == "docker" || options.contains(&"proof-stdin") || options.contains(&"proxy-stdin") {
		check(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) })?;
	}
	let token = (*mode == "docker" && *kind != "background")
		.then(key)
		.transpose()?;
	let proof = if options.contains(&"proof-stdin") {
		Some(key()?)
	} else {
		token.clone()
	};
	let proxy = if options.contains(&"proxy-stdin") {
		let s = secret(2048)?;
		ensure!(s.starts_with("http://aidash:"), "invalid process proxy");
		Some(s)
	} else {
		None
	};
	let req = Request {
		mode,
		kind,
		id,
		run,
		cwd,
		timeout,
		uid,
		code,
		limit: cap.parse()?,
		proof,
		proxy,
		inspect_downloads,
		private_files,
	};
	ensure!(
		!req.background() || (timeout.is_none() && *mode != "docker") || req.proof.is_some(),
		"Background process requires result proof"
	);
	let result = if req.background() || req.adopt() {
		detached(&req)?
	} else {
		req.supervise(&mut None)?
	};
	if req.background() {
		println!("{result}");
		return Ok(());
	}
	if let Some(token) = token {
		eprintln!("\x1eaidash-result:{token}:{result}")
	}
	ensure!(
		matches!(
			result["status"].as_str(),
			Some("completed" | "timed_out" | "stopped")
		),
		"termination unconfirmed"
	);
	Ok(())
}
#[test]
fn diagnostic_evidence() -> Result<()> {
	assert!(fork_failure(
		b"sh: fork: retry: Resource temporarily unavailable\n"
	));
	assert!(!fork_failure(b"echo cannot fork safely"));
	let d = tempfile::tempdir()?;
	fs::write(d.path().join("pids.max"), "12")?;
	fs::write(d.path().join("pids.current"), "11")?;
	assert_eq!(cgroup(d.path(), 64), (true, None));
	fs::write(d.path().join("pids.current"), "12")?;
	assert_eq!(cgroup(d.path(), 64), (true, Some(12)));
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::shell_selector;
	use std::{fs, path::Path, process::Command};

	fn run(bash: &str, code: &str, hook: Option<&Path>) -> (Option<i32>, String) {
		let mut command = Command::new("/bin/sh");
		command.args(["-c", &shell_selector(bash), "aidash-shell", code]);
		command.env_remove("BASH_ENV");
		if let Some(hook) = hook {
			command.env("BASH_ENV", hook);
		}
		let output = command.output().unwrap();
		(
			output.status.code(),
			String::from_utf8(output.stdout).unwrap(),
		)
	}

	#[test]
	fn bash_expands_braces_and_takes_the_command_as_one_argument() {
		assert!(
			Path::new("/bin/bash").is_file(),
			"this test needs /bin/bash"
		);
		assert_eq!(
			run("/bin/bash", "echo {ocr.md,log.json}", None),
			(Some(0), "ocr.md log.json\n".into())
		);
		assert_eq!(
			run("/bin/bash", r#"printf '%s|' "a b" '$1' "$#"; exit 7"#, None),
			(Some(7), "a b|$1|0|".into())
		);
	}

	#[test]
	fn an_image_bash_hook_does_not_run_before_the_command() {
		assert!(
			Path::new("/bin/bash").is_file(),
			"this test needs /bin/bash"
		);
		let hook = std::env::temp_dir().join(format!("aidash-bash-env-{}", std::process::id()));
		fs::write(&hook, "echo hooked; exit 3\n").unwrap();
		let result = run("/bin/bash", "echo \"$BASH_ENV\"", Some(&hook));
		fs::remove_file(&hook).unwrap();
		assert_eq!(result, (Some(0), format!("{}\n", hook.display())));
	}

	#[test]
	fn without_a_bash_file_the_command_runs_under_sh() {
		let directory = std::env::temp_dir();
		for bash in ["/nonexistent/bash", directory.to_str().unwrap()] {
			assert_eq!(
				run(bash, "echo fallback; exit 7", None),
				(Some(7), "fallback\n".into())
			);
		}
	}
}
