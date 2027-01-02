//! Unix domain socket delegated Sandbox execution server (ADR 0298).
//!
//! Runs inside the `execution` Sandbox container during a `delegated_auth` ACP
//! turn (`supervise normal acp-delegated ...`). Authenticates per-turn requests
//! from `aidash-acp` (`acp-auth` container), confines `cwd` inside the guest
//! `/work` or `/context` roots, spawns `guest-exec` subprocesses with Workspace
//! egress proxy settings and filtered environment variables, streams stdin /
//! stdout / stderr / signals over 4-byte length-prefixed JSON frames, and
//! guarantees all delegated descendants are SIGKILLed and reaped on turn end.
use super::*;
use aidash_runner_protocol::job::{
	DELEGATED_EXEC_SOCKET_PATH, DELEGATED_EXEC_TOKEN_PATH, DelegatedExecFrame,
	DelegatedExecRequest, MAX_DELEGATED_EXEC_FRAME_BYTES, decode_delegated_frame,
	encode_delegated_frame,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
	collections::{HashSet, VecDeque},
	ffi::OsString,
	net::Shutdown,
	os::unix::{
		net::{UnixListener, UnixStream},
		process::{CommandExt, ExitStatusExt},
	},
	path::Component,
	process::{Command, Stdio},
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	},
};

pub const DELEGATED_UID: u32 = 10000;
pub const DELEGATED_GID: u32 = 10000;
pub const DELEGATED_EXEC_DIR: &str = "/run/aidash-acp-exec";
const OUTPUT_FRAME_CHUNK: usize = 16 * 1024;
const MAX_SYMLINK_HOPS: usize = 40;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const SOCKET_POLL_TIMEOUT: Duration = Duration::from_millis(50);
const POST_EXIT_DRAIN_GRACE: Duration = Duration::from_millis(250);
const REQUEST_POLL: Duration = Duration::from_millis(100);

pub struct ServerConfig {
	pub operation_id: String,
	pub rootfs: PathBuf,
	pub socket_path: PathBuf,
	pub token_path: PathBuf,
	pub proxy: Option<String>,
	pub inspect_downloads: bool,
	pub timeout: Option<Duration>,
	pub use_guest_exec: bool,
	pub reap_subreaper: bool,
	pub stop_file: PathBuf,
	pub stop_command_file: PathBuf,
	pub finish_file: PathBuf,
}

#[derive(Default)]
struct Lifecycle {
	shutting_down: bool,
	active_pids: HashSet<i32>,
	active_streams: Vec<UnixStream>,
}

struct SharedState {
	config: ServerConfig,
	token: String,
	lifecycle: Mutex<Lifecycle>,
}

/// Environment variables that must never be forwarded from `DelegatedExecRequest.env`
/// into the Sandbox guest process (ADR 0298).
pub fn is_blocked_delegated_env(key: &str) -> bool {
	key.is_empty()
		|| key.contains(['=', '\0'])
		|| key.starts_with("AIDASH_")
		|| key.starts_with("KUBERNETES_")
		|| key.starts_with("AGY_")
		|| matches!(
			key,
			"HTTP_PROXY"
				| "HTTPS_PROXY"
				| "http_proxy"
				| "https_proxy"
				| "NO_PROXY" | "no_proxy"
				| "NODE_USE_ENV_PROXY"
		)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
	if a.len() != b.len() {
		return false;
	}
	let mut diff = 0u8;
	for (&x, &y) in a.iter().zip(b.iter()) {
		diff |= x ^ y;
	}
	std::hint::black_box(diff) == 0
}

fn generate_turn_token() -> Result<String> {
	let mut bytes = [0u8; 32];
	File::open("/dev/urandom")?.read_exact(&mut bytes)?;
	let mut out = String::with_capacity(64);
	for b in bytes {
		use std::fmt::Write as _;
		let _ = write!(&mut out, "{b:02x}");
	}
	Ok(out)
}

fn is_root() -> bool {
	unsafe { libc::geteuid() == 0 }
}

/// Create or harden a shared delegated directory (`0o700`, `10000:10000` when root).
pub fn ensure_delegated_dir(dir: &Path) -> Result<()> {
	mkdir(dir)?;
	fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
	if is_root() {
		std::os::unix::fs::chown(dir, Some(DELEGATED_UID), Some(DELEGATED_GID))?;
	}
	Ok(())
}

fn remove_if_exists(path: &Path) {
	let _ = fs::remove_file(path);
}

/// Remove `exec.sock`, `turn.token`, and any temporary socket/token artifacts inside `dir`.
pub fn cleanup_exec_dir_at(dir: &Path) {
	let Ok(entries) = fs::read_dir(dir) else {
		return;
	};
	for entry in entries.flatten() {
		let path = entry.path();
		if entry.file_type().is_ok_and(|t| t.is_dir()) {
			let _ = fs::remove_dir_all(path);
		} else {
			let _ = fs::remove_file(path);
		}
	}
}

pub fn cleanup_exec_dir() {
	cleanup_exec_dir_at(Path::new(DELEGATED_EXEC_DIR));
	remove_if_exists(Path::new(DELEGATED_EXEC_SOCKET_PATH));
	remove_if_exists(Path::new(DELEGATED_EXEC_TOKEN_PATH));
}

fn write_token_atomic(path: &Path, token: &str) -> Result<()> {
	let parent = path.parent().context("missing token parent")?;
	ensure_delegated_dir(parent)?;
	let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
	tmp.write_all(token.as_bytes())?;
	tmp.as_file()
		.set_permissions(fs::Permissions::from_mode(0o600))?;
	if is_root() {
		std::os::unix::fs::fchown(tmp.as_file(), Some(DELEGATED_UID), Some(DELEGATED_GID))?;
	}
	tmp.as_file().sync_all()?;
	tmp.persist(path)?;
	File::open(parent)?.sync_all()?;
	Ok(())
}

fn bind_socket_atomic(path: &Path) -> Result<UnixListener> {
	let parent = path.parent().context("missing socket parent")?;
	ensure_delegated_dir(parent)?;
	remove_if_exists(path);
	let tmp_path = parent.join(format!(".exec.sock.{}.tmp", std::process::id()));
	remove_if_exists(&tmp_path);
	let listener = UnixListener::bind(&tmp_path)?;
	fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
	if is_root() {
		std::os::unix::fs::lchown(&tmp_path, Some(DELEGATED_UID), Some(DELEGATED_GID))?;
	}
	fs::rename(&tmp_path, path)?;
	File::open(parent)?.sync_all()?;
	Ok(listener)
}

/// Resolve and confine `raw_cwd` within `rootfs`'s `/work` or `/context` trees
/// using chroot-equivalent symlink resolution (never following symlinks into the
/// host filesystem, rejecting escapes, symlink loops, and non-directories).
/// Returns the normalized guest absolute path (`"/work"`, `"/work/..."`,
/// `"/context"`, or `"/context/..."`).
pub fn resolve_confined_cwd(rootfs: &Path, raw_cwd: &str) -> Result<String> {
	ensure!(
		!raw_cwd.is_empty() && !raw_cwd.contains('\0'),
		"cwd must be a non-empty path without NUL bytes"
	);
	let initial = if raw_cwd.starts_with('/') {
		PathBuf::from(raw_cwd)
	} else {
		PathBuf::from("/work").join(raw_cwd)
	};
	let mut resolved: Vec<OsString> = Vec::new();
	let mut hops = 0usize;

	#[derive(Clone)]
	enum Step {
		Root,
		Parent,
		Normal(OsString),
	}

	let push_front_path = |queue: &mut VecDeque<Step>, p: &Path| {
		let mut items = Vec::new();
		for c in p.components() {
			match c {
				Component::RootDir => items.push(Step::Root),
				Component::CurDir => {}
				Component::ParentDir => items.push(Step::Parent),
				Component::Normal(s) => items.push(Step::Normal(s.to_os_string())),
				Component::Prefix(_) => {}
			}
		}
		for item in items.into_iter().rev() {
			queue.push_front(item);
		}
	};

	let mut queue: VecDeque<Step> = VecDeque::new();
	push_front_path(&mut queue, &initial);

	while let Some(step) = queue.pop_front() {
		match step {
			Step::Root => resolved.clear(),
			Step::Parent => {
				resolved.pop();
			}
			Step::Normal(name) => {
				let mut candidate = rootfs.to_path_buf();
				for part in &resolved {
					candidate.push(part);
				}
				candidate.push(&name);
				let meta = fs::symlink_metadata(&candidate)
					.with_context(|| format!("cwd path does not exist: {raw_cwd}"))?;
				if meta.file_type().is_symlink() {
					hops += 1;
					ensure!(hops <= MAX_SYMLINK_HOPS, "too many symbolic links in cwd");
					let target = fs::read_link(&candidate)?;
					push_front_path(&mut queue, &target);
				} else {
					resolved.push(name);
				}
			}
		}
	}

	let first = resolved
		.first()
		.and_then(|s| s.to_str())
		.context("cwd escapes /work or /context")?;
	ensure!(
		matches!(first, "work" | "context"),
		"cwd must reside inside /work or /context"
	);
	let mut host_target = rootfs.to_path_buf();
	let mut guest_path = String::new();
	for part in &resolved {
		let text = part.to_str().context("cwd contains non-UTF-8 component")?;
		ensure!(
			!text.is_empty() && !text.contains('/') && text != "." && text != "..",
			"invalid cwd component"
		);
		host_target.push(part);
		guest_path.push('/');
		guest_path.push_str(text);
	}
	let final_meta = fs::symlink_metadata(&host_target)
		.with_context(|| format!("cwd does not exist: {guest_path}"))?;
	ensure!(final_meta.is_dir(), "cwd is not a directory");
	Ok(guest_path)
}

fn read_frame_bytes(stream: &mut UnixStream) -> io::Result<Option<Vec<u8>>> {
	let mut header = [0u8; 4];
	match stream.read_exact(&mut header) {
		Ok(()) => {}
		Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
		Err(e) => return Err(e),
	}
	let len = u32::from_be_bytes(header) as usize;
	if len == 0 || len > MAX_DELEGATED_EXEC_FRAME_BYTES {
		return Err(io::Error::new(
			io::ErrorKind::InvalidData,
			"delegated frame exceeds size bound",
		));
	}
	let mut payload = vec![0u8; len];
	stream.read_exact(&mut payload)?;
	Ok(Some(payload))
}

fn send_frame(writer: &Mutex<UnixStream>, frame: &DelegatedExecFrame) -> io::Result<()> {
	let encoded = encode_delegated_frame(frame)
		.map_err(|msg| io::Error::new(io::ErrorKind::InvalidData, msg))?;
	let mut guard = writer
		.lock()
		.map_err(|_| io::Error::other("socket writer poisoned"))?;
	guard.write_all(&encoded)?;
	guard.flush()
}

fn build_child_command(
	config: &ServerConfig,
	req: &DelegatedExecRequest,
	confined_cwd: &str,
) -> Result<Command> {
	ensure!(
		!req.program.is_empty()
			&& !req.program.contains('\0')
			&& !req.args.iter().any(|a| a.contains('\0')),
		"invalid delegated command"
	);
	let mut cmd = if config.use_guest_exec {
		let mut c = Command::new(env::current_exe()?);
		c.arg("guest-exec");
		for (k, v) in &req.env {
			if !is_blocked_delegated_env(k) && !v.contains('\0') {
				c.arg("--env").arg(format!("{k}={v}"));
			}
		}
		c.arg("normal").arg(&config.rootfs).arg(confined_cwd);
		if req.shell {
			c.args([
				"/bin/sh",
				"-c",
				&crate::supervise::shell_selector("/bin/bash"),
				"aidash-shell",
				&req.program,
			]);
		} else {
			c.arg(&req.program);
			c.args(&req.args);
		}
		for k in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
			c.env_remove(k);
			if let Some(p) = &config.proxy {
				c.env(k, p);
			}
		}
		if config.inspect_downloads {
			c.env("AIDASH_INSPECT_DOWNLOADS", "1");
		} else {
			c.env_remove("AIDASH_INSPECT_DOWNLOADS");
		}
		c.env_remove("NODE_USE_ENV_PROXY");
		c
	} else {
		let mut c = if req.shell {
			let mut sh = Command::new("/bin/sh");
			sh.args([
				"-c",
				&crate::supervise::shell_selector("/bin/bash"),
				"aidash-shell",
				&req.program,
			]);
			sh
		} else {
			let mut direct = Command::new(&req.program);
			direct.args(&req.args);
			direct
		};
		c.env_clear();
		if let Some(path) = env::var_os("PATH") {
			c.env("PATH", path);
		}
		for k in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
			if let Some(p) = &config.proxy {
				c.env(k, p);
			}
		}
		if config.inspect_downloads {
			c.env("AIDASH_INSPECT_DOWNLOADS", "1");
		}
		for (k, v) in &req.env {
			if !is_blocked_delegated_env(k) && !v.contains('\0') {
				c.env(k, v);
			}
		}
		let host_cwd = config.rootfs.join(confined_cwd.trim_start_matches('/'));
		c.current_dir(host_cwd);
		c
	};
	cmd.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.process_group(0);
	Ok(cmd)
}

fn set_nonblocking(fd: i32) -> io::Result<()> {
	let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
	if flags < 0 {
		return Err(io::Error::last_os_error());
	}
	if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(())
}

fn drain_pipe(
	pipe: &mut Option<impl Read + AsRawFd>,
	is_stderr: bool,
	writer: &Mutex<UnixStream>,
) -> bool {
	let Some(reader) = pipe.as_mut() else {
		return false;
	};
	let mut any = false;
	let mut buf = [0u8; OUTPUT_FRAME_CHUNK];
	loop {
		match reader.read(&mut buf) {
			Ok(0) => {
				*pipe = None;
				break;
			}
			Ok(n) => {
				any = true;
				let data = STANDARD.encode(&buf[..n]);
				let frame = if is_stderr {
					DelegatedExecFrame::Stderr { data }
				} else {
					DelegatedExecFrame::Stdout { data }
				};
				if send_frame(writer, &frame).is_err() {
					*pipe = None;
					break;
				}
			}
			Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
			Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
			Err(_) => {
				*pipe = None;
				break;
			}
		}
	}
	any
}

fn handle_connection(mut stream: UnixStream, state: Arc<SharedState>) {
	let Ok(writer_stream) = stream.try_clone() else {
		return;
	};
	let writer = Mutex::new(writer_stream);
	let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
	let raw = match read_frame_bytes(&mut stream) {
		Ok(Some(bytes)) => bytes,
		_ => {
			let _ = send_frame(
				&writer,
				&DelegatedExecFrame::Exit {
					exit_code: 126,
					error: Some("invalid delegated exec handshake".into()),
				},
			);
			return;
		}
	};
	let req: DelegatedExecRequest = match decode_delegated_frame(&raw) {
		Ok(r) => r,
		Err(err) => {
			let _ = send_frame(
				&writer,
				&DelegatedExecFrame::Exit {
					exit_code: 126,
					error: Some(err.into()),
				},
			);
			return;
		}
	};

	let op_match = ct_eq(
		req.operation_id.as_bytes(),
		state.config.operation_id.as_bytes(),
	);
	let token_match = ct_eq(req.token.as_bytes(), state.token.as_bytes());
	if !(op_match & token_match) {
		let _ = send_frame(
			&writer,
			&DelegatedExecFrame::Exit {
				exit_code: 126,
				error: Some("unauthorized delegated exec request".into()),
			},
		);
		return;
	}

	let confined_cwd = match resolve_confined_cwd(&state.config.rootfs, &req.cwd) {
		Ok(cwd) => cwd,
		Err(err) => {
			let _ = send_frame(
				&writer,
				&DelegatedExecFrame::Exit {
					exit_code: 126,
					error: Some(format!("invalid cwd: {err}")),
				},
			);
			return;
		}
	};

	let mut cmd = match build_child_command(&state.config, &req, &confined_cwd) {
		Ok(cmd) => cmd,
		Err(err) => {
			let _ = send_frame(
				&writer,
				&DelegatedExecFrame::Exit {
					exit_code: 126,
					error: Some(err.to_string()),
				},
			);
			return;
		}
	};

	let mut child = {
		let Ok(mut guard) = state.lifecycle.lock() else {
			return;
		};
		if guard.shutting_down {
			drop(guard);
			let _ = send_frame(
				&writer,
				&DelegatedExecFrame::Exit {
					exit_code: 126,
					error: Some("turn is shutting down".into()),
				},
			);
			return;
		}
		match cmd.spawn() {
			Ok(c) => {
				guard.active_pids.insert(c.id() as i32);
				if let Ok(dup) = stream.try_clone() {
					guard.active_streams.push(dup);
				}
				c
			}
			Err(err) => {
				drop(guard);
				let _ = send_frame(
					&writer,
					&DelegatedExecFrame::Exit {
						exit_code: 126,
						error: Some(format!("failed to spawn delegated command: {err}")),
					},
				);
				return;
			}
		}
	};

	let pid = child.id() as i32;
	let mut child_stdin = child.stdin.take();
	let mut child_stdout = child.stdout.take();
	let mut child_stderr = child.stderr.take();
	if let Some(ref out) = child_stdout {
		let _ = set_nonblocking(out.as_raw_fd());
	}
	if let Some(ref err) = child_stderr {
		let _ = set_nonblocking(err.as_raw_fd());
	}

	let child_done = AtomicBool::new(false);
	let _ = stream.set_read_timeout(Some(SOCKET_POLL_TIMEOUT));
	let mut exit_code = 1i32;

	std::thread::scope(|scope| {
		let child_done_ref = &child_done;
		let state_ref = &state;
		scope.spawn(move || {
			loop {
				if child_done_ref.load(Ordering::Acquire) {
					break;
				}
				if state_ref.lifecycle.lock().is_ok_and(|g| g.shutting_down) {
					break;
				}
				match read_frame_bytes(&mut stream) {
					Ok(Some(bytes)) => {
						let Ok(frame) = decode_delegated_frame::<DelegatedExecFrame>(&bytes) else {
							break;
						};
						match frame {
							DelegatedExecFrame::Stdin { data } => {
								if let Ok(decoded) = STANDARD.decode(data)
									&& let Some(stdin) = child_stdin.as_mut()
									&& stdin.write_all(&decoded).is_err()
								{
									child_stdin = None;
								}
							}
							DelegatedExecFrame::StdinEof => {
								child_stdin = None;
							}
							DelegatedExecFrame::Signal { signal } => {
								if (1..=31).contains(&signal)
									&& !child_done_ref.load(Ordering::Acquire)
								{
									unsafe {
										libc::kill(-pid, signal);
									}
								}
							}
							DelegatedExecFrame::Stdout { .. }
							| DelegatedExecFrame::Stderr { .. }
							| DelegatedExecFrame::Exit { .. } => {}
						}
					}
					Ok(None) => {
						child_stdin = None;
						break;
					}
					Err(e)
						if matches!(
							e.kind(),
							io::ErrorKind::WouldBlock
								| io::ErrorKind::TimedOut
								| io::ErrorKind::Interrupted
						) =>
					{
						continue;
					}
					Err(_) => {
						child_stdin = None;
						break;
					}
				}
			}
			drop(child_stdin);
		});

		let mut exited_at: Option<Instant> = None;
		loop {
			let mut pfds = Vec::with_capacity(2);
			if let Some(ref out) = child_stdout {
				pfds.push(libc::pollfd {
					fd: out.as_raw_fd(),
					events: libc::POLLIN,
					revents: 0,
				});
			}
			if let Some(ref err) = child_stderr {
				pfds.push(libc::pollfd {
					fd: err.as_raw_fd(),
					events: libc::POLLIN,
					revents: 0,
				});
			}
			if !pfds.is_empty() {
				let _ = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 25) };
			} else {
				sleep(Duration::from_millis(10));
			}

			let mut drained = false;
			drained |= drain_pipe(&mut child_stdout, false, &writer);
			drained |= drain_pipe(&mut child_stderr, true, &writer);

			if exited_at.is_none()
				&& let Ok(Some(status)) = child.try_wait()
			{
				exit_code = status
					.code()
					.unwrap_or_else(|| status.signal().map(|s| 128 + s).unwrap_or(1));
				exited_at = Some(Instant::now());
				child_done.store(true, Ordering::Release);
				if let Ok(mut guard) = state.lifecycle.lock() {
					guard.active_pids.remove(&pid);
				}
			}

			if let Some(at) = exited_at {
				let shutting_down = state.lifecycle.lock().is_ok_and(|g| g.shutting_down);
				if (child_stdout.is_none() && child_stderr.is_none())
					|| shutting_down
					|| (!drained && at.elapsed() >= POST_EXIT_DRAIN_GRACE)
				{
					break;
				}
			}
		}

		// Wake up the stdin reader thread immediately.
		if let Ok(guard) = writer.lock() {
			let _ = guard.shutdown(Shutdown::Read);
		}
	});

	let _ = send_frame(
		&writer,
		&DelegatedExecFrame::Exit {
			exit_code,
			error: None,
		},
	);
	if let Ok(guard) = writer.lock() {
		let _ = guard.shutdown(Shutdown::Both);
	}
}

#[cfg(target_os = "linux")]
fn kill_all_task_children() -> Result<()> {
	for task in fs::read_dir("/proc/self/task")? {
		let task = task?;
		let Ok(text) = fs::read_to_string(task.path().join("children")) else {
			continue;
		};
		for child in text.split_whitespace() {
			let pid = child.parse::<i32>()?;
			ensure!(pid > 1, "invalid child");
			unsafe {
				libc::kill(-pid, libc::SIGKILL);
				libc::kill(pid, libc::SIGKILL);
			}
		}
	}
	Ok(())
}

fn reap_all() -> bool {
	loop {
		let n = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
		if n <= 0 {
			return n < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD);
		}
	}
}

fn read_finish_code(path: &Path) -> Option<i32> {
	let data = fs::read(path).ok()?;
	let val: Value = serde_json::from_slice(&data).ok()?;
	val["exit_code"]
		.as_i64()
		.and_then(|c| i32::try_from(c).ok())
}

/// Run the per-turn delegated Unix socket server until stop, finish, or timeout.
pub fn run_server(
	config: ServerConfig,
	external_stop: &AtomicBool,
	mut on_interim_unconfirmed: impl FnMut(),
) -> Result<Value> {
	let token = generate_turn_token()?;
	write_token_atomic(&config.token_path, &token)?;
	let listener = bind_socket_atomic(&config.socket_path)?;
	listener.set_nonblocking(true)?;

	let socket_path = config.socket_path.clone();
	let token_path = config.token_path.clone();
	let stop_file = config.stop_file.clone();
	let stop_command_file = config.stop_command_file.clone();
	let finish_file = config.finish_file.clone();
	let timeout = config.timeout;
	let reap_subreaper = config.reap_subreaper;

	let state = Arc::new(SharedState {
		config,
		token,
		lifecycle: Mutex::new(Lifecycle::default()),
	});

	let started = Instant::now();
	let mut looked = started;
	let mut workers: Vec<std::thread::JoinHandle<()>> = Vec::new();
	let mut timed_out = false;
	let mut finished_code: Option<i32> = None;

	loop {
		loop {
			match listener.accept() {
				Ok((stream, _)) => {
					let st = state.clone();
					workers.push(std::thread::spawn(move || handle_connection(stream, st)));
				}
				Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
				Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
				Err(_) => break,
			}
		}

		// Reclaim finished connection threads so long turns do not accumulate handles.
		let mut still_running = Vec::with_capacity(workers.len());
		for handle in workers {
			if handle.is_finished() {
				let _ = handle.join();
			} else {
				still_running.push(handle);
			}
		}
		workers = still_running;

		let sig_stop = external_stop.load(Ordering::Relaxed);
		if timeout.is_some_and(|t| started.elapsed() >= t) {
			timed_out = true;
			break;
		}
		if sig_stop || looked.elapsed() >= REQUEST_POLL {
			looked = Instant::now();
			if stop_file.exists() || stop_command_file.exists() {
				break;
			}
			if let Some(code) = read_finish_code(&finish_file) {
				finished_code = Some(code);
				break;
			}
			if sig_stop {
				break;
			}
		}
		sleep(Duration::from_millis(10));
	}

	// Phase 1: Immediately unlink socket & token and close listener to block new spawns.
	remove_if_exists(&socket_path);
	remove_if_exists(&token_path);
	drop(listener);

	// Phase 2: Mark shutting_down, SIGKILL all active process groups, wake all socket readers.
	{
		if let Ok(mut guard) = state.lifecycle.lock() {
			guard.shutting_down = true;
			for &pid in &guard.active_pids {
				if pid > 1 {
					unsafe {
						libc::kill(-pid, libc::SIGKILL);
						libc::kill(pid, libc::SIGKILL);
					}
				}
			}
			for s in guard.active_streams.drain(..) {
				let _ = s.shutdown(Shutdown::Both);
			}
		}
	}

	// Wait for all connection worker threads to finish spawning/waiting.
	for handle in workers {
		let _ = handle.join();
	}

	// Phase 3: Reap all remaining descendants (including detached background processes).
	if reap_subreaper {
		let stop_started = Instant::now();
		let mut reported_unconfirmed = false;
		loop {
			#[cfg(target_os = "linux")]
			let signalled = kill_all_task_children().is_ok();
			#[cfg(not(target_os = "linux"))]
			let signalled = true;
			if reap_all() {
				break;
			}
			if !reported_unconfirmed
				&& (!signalled || stop_started.elapsed() >= Duration::from_secs(5))
			{
				reported_unconfirmed = true;
				on_interim_unconfirmed();
			}
			sleep(if reported_unconfirmed {
				REQUEST_POLL
			} else {
				Duration::from_millis(10)
			});
		}
	}

	let receipt = if stop_file.exists() || stop_command_file.exists() {
		json!({"status": "stopped", "exit_code": null})
	} else if let Some(code) = finished_code.or_else(|| read_finish_code(&finish_file)) {
		json!({"status": "completed", "exit_code": code})
	} else if timed_out {
		json!({"status": "timed_out", "exit_code": null})
	} else {
		json!({"status": "stopped", "exit_code": null})
	};
	Ok(receipt)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn send_client_req(stream: &mut UnixStream, value: &DelegatedExecRequest) {
		let bytes = encode_delegated_frame(value).unwrap();
		stream.write_all(&bytes).unwrap();
		stream.flush().unwrap();
	}

	fn send_client_frame(stream: &mut UnixStream, value: &DelegatedExecFrame) {
		let bytes = encode_delegated_frame(value).unwrap();
		stream.write_all(&bytes).unwrap();
		stream.flush().unwrap();
	}

	fn recv_client_frame(stream: &mut UnixStream) -> DelegatedExecFrame {
		let bytes = read_frame_bytes(stream)
			.unwrap()
			.expect("expected delegated frame");
		decode_delegated_frame(&bytes).unwrap()
	}

	#[test]
	fn cwd_confinement_allows_work_and_context_and_rejects_symlink_escapes() {
		let tmp = tempfile::tempdir().unwrap();
		let root = tmp.path();
		fs::create_dir_all(root.join("work/sub")).unwrap();
		fs::create_dir_all(root.join("context/plugins/demo")).unwrap();
		fs::create_dir_all(root.join("etc")).unwrap();
		fs::write(root.join("work/file.txt"), b"x").unwrap();

		// Safe internal symlinks (absolute guest-style & relative)
		std::os::unix::fs::symlink("/work/sub", root.join("work/link_abs_work")).unwrap();
		std::os::unix::fs::symlink("sub", root.join("work/link_rel_work")).unwrap();
		std::os::unix::fs::symlink("/context/plugins", root.join("work/link_context")).unwrap();
		// Escape symlinks
		std::os::unix::fs::symlink("/etc", root.join("work/escape_abs")).unwrap();
		std::os::unix::fs::symlink("../../etc", root.join("work/escape_rel")).unwrap();
		std::os::unix::fs::symlink("../etc", root.join("context/escape_ctx")).unwrap();
		std::os::unix::fs::symlink("loop_a", root.join("work/loop_a")).unwrap();

		assert_eq!(resolve_confined_cwd(root, "/work").unwrap(), "/work");
		assert_eq!(resolve_confined_cwd(root, ".").unwrap(), "/work");
		assert_eq!(resolve_confined_cwd(root, "sub").unwrap(), "/work/sub");
		assert_eq!(
			resolve_confined_cwd(root, "/work/link_abs_work").unwrap(),
			"/work/sub"
		);
		assert_eq!(
			resolve_confined_cwd(root, "/work/link_rel_work").unwrap(),
			"/work/sub"
		);
		assert_eq!(
			resolve_confined_cwd(root, "/context/plugins/demo").unwrap(),
			"/context/plugins/demo"
		);
		assert_eq!(
			resolve_confined_cwd(root, "/work/link_context/demo").unwrap(),
			"/context/plugins/demo"
		);

		for bad_cwd in [
			"",
			"/",
			"/etc",
			"/work/../etc",
			"/context/../etc",
			"/work/escape_abs",
			"/work/escape_rel",
			"/context/escape_ctx",
			"/work/loop_a",
			"/work/file.txt",
			"/work/nonexistent",
		] {
			assert!(
				resolve_confined_cwd(root, bad_cwd).is_err(),
				"cwd `{bad_cwd}` must be rejected"
			);
		}
	}

	#[test]
	fn blocked_env_filters_sensitive_and_proxy_prefixes() {
		for blocked in [
			"",
			"AIDASH_POD_UID",
			"AIDASH_ACP_CONTROL_TOKEN",
			"KUBERNETES_SERVICE_HOST",
			"AGY_AUTH_TOKEN",
			"HTTP_PROXY",
			"HTTPS_PROXY",
			"http_proxy",
			"https_proxy",
			"NO_PROXY",
			"no_proxy",
			"NODE_USE_ENV_PROXY",
		] {
			assert!(
				is_blocked_delegated_env(blocked),
				"{blocked} must be blocked"
			);
		}
		for allowed in ["PATH", "HOME", "FOO", "PLUGIN_DATA", "RUST_LOG"] {
			assert!(
				!is_blocked_delegated_env(allowed),
				"{allowed} must be allowed"
			);
		}
	}

	#[test]
	fn delegated_server_auth_streaming_signals_concurrency_and_cleanup() {
		let tmp = tempfile::tempdir().unwrap();
		let root = tmp.path().join("rootfs");
		fs::create_dir_all(root.join("work/project")).unwrap();
		fs::create_dir_all(root.join("context/plugin")).unwrap();
		fs::create_dir_all(root.join("etc")).unwrap();
		std::os::unix::fs::symlink("/etc", root.join("work/escape")).unwrap();

		let exec_dir = tmp.path().join("exec");
		let ops_dir = tmp.path().join("ops");
		fs::create_dir_all(&ops_dir).unwrap();
		let sock = exec_dir.join("exec.sock");
		let tok_file = exec_dir.join("turn.token");
		let stop_file = ops_dir.join("op.stop");
		let stop_cmd_file = ops_dir.join("op.stop-command");
		let finish_file = ops_dir.join("op.finish");
		let op_id = "00000000-0000-0000-0000-000000000123".to_owned();

		let config = ServerConfig {
			operation_id: op_id.clone(),
			rootfs: root.clone(),
			socket_path: sock.clone(),
			token_path: tok_file.clone(),
			proxy: Some("http://aidash:proxy-secret@192.0.2.20:3128".into()),
			inspect_downloads: true,
			timeout: Some(Duration::from_secs(30)),
			use_guest_exec: false,
			reap_subreaper: false,
			stop_file: stop_file.clone(),
			stop_command_file: stop_cmd_file,
			finish_file: finish_file.clone(),
		};
		let stop_flag = Arc::new(AtomicBool::new(false));
		let stop_clone = stop_flag.clone();
		let server_thread = std::thread::spawn(move || run_server(config, &stop_clone, || {}));

		// Wait for socket and token to appear with 0o600 permissions.
		let start = Instant::now();
		while !sock.exists() || !tok_file.exists() {
			assert!(
				start.elapsed() < Duration::from_secs(5),
				"server did not start"
			);
			sleep(Duration::from_millis(10));
		}
		assert_eq!(
			fs::metadata(&tok_file).unwrap().permissions().mode() & 0o777,
			0o600
		);
		assert_eq!(
			fs::metadata(&sock).unwrap().permissions().mode() & 0o777,
			0o600
		);
		let token = fs::read_to_string(&tok_file).unwrap();
		assert_eq!(token.len(), 64);

		// 1. Wrong token rejected with exit_code 126.
		{
			let mut conn = UnixStream::connect(&sock).unwrap();
			send_client_req(
				&mut conn,
				&DelegatedExecRequest {
					operation_id: op_id.clone(),
					token: "0".repeat(64),
					program: "echo hi".into(),
					args: vec![],
					shell: true,
					cwd: "/work".into(),
					env: Default::default(),
				},
			);
			let frame = recv_client_frame(&mut conn);
			assert!(matches!(
				frame,
				DelegatedExecFrame::Exit {
					exit_code: 126,
					error: Some(_)
				}
			));
		}

		// 2. Symlink escape in cwd rejected with exit_code 126.
		{
			let mut conn = UnixStream::connect(&sock).unwrap();
			send_client_req(
				&mut conn,
				&DelegatedExecRequest {
					operation_id: op_id.clone(),
					token: token.clone(),
					program: "pwd".into(),
					args: vec![],
					shell: true,
					cwd: "/work/escape".into(),
					env: Default::default(),
				},
			);
			let frame = recv_client_frame(&mut conn);
			assert!(matches!(
				frame,
				DelegatedExecFrame::Exit {
					exit_code: 126,
					error: Some(_)
				}
			));
		}

		// 3. Stdin -> stdout + stderr + env filtering + proxy injection + /context cwd.
		{
			let mut conn = UnixStream::connect(&sock).unwrap();
			let mut env = std::collections::BTreeMap::new();
			env.insert("SAFE_VAR".into(), "hello-safe".into());
			env.insert("AIDASH_SECRET".into(), "must-not-pass".into());
			env.insert("AGY_TOKEN".into(), "must-not-pass".into());
			env.insert("KUBERNETES_PORT".into(), "must-not-pass".into());
			env.insert("HTTPS_PROXY".into(), "http://evil:9999".into());
			send_client_req(
				&mut conn,
				&DelegatedExecRequest {
					operation_id: op_id.clone(),
					token: token.clone(),
					program: r#"read line; printf 'IN=%s SAFE=%s AID=%s AGY=%s K8S=%s PROXY=%s INSP=%s\n' "$line" "$SAFE_VAR" "$AIDASH_SECRET" "$AGY_TOKEN" "$KUBERNETES_PORT" "$HTTPS_PROXY" "$AIDASH_INSPECT_DOWNLOADS"; echo "err-msg" >&2"#.into(),
					args: vec![],
					shell: true,
					cwd: "/context/plugin".into(),
					env,
				},
			);
			send_client_frame(
				&mut conn,
				&DelegatedExecFrame::Stdin {
					data: STANDARD.encode(b"from-stdin\n"),
				},
			);
			send_client_frame(&mut conn, &DelegatedExecFrame::StdinEof);
			let mut stdout = Vec::new();
			let mut stderr = Vec::new();
			let exit_code;
			loop {
				match recv_client_frame(&mut conn) {
					DelegatedExecFrame::Stdout { data } => {
						stdout.extend(STANDARD.decode(data).unwrap());
					}
					DelegatedExecFrame::Stderr { data } => {
						stderr.extend(STANDARD.decode(data).unwrap());
					}
					DelegatedExecFrame::Exit {
						exit_code: c,
						error,
					} => {
						assert!(error.is_none());
						exit_code = c;
						break;
					}
					other => panic!("unexpected frame: {other:?}"),
				}
			}
			assert_eq!(exit_code, 0);
			assert_eq!(
				String::from_utf8(stdout).unwrap(),
				"IN=from-stdin SAFE=hello-safe AID= AGY= K8S= PROXY=http://aidash:proxy-secret@192.0.2.20:3128 INSP=1\n"
			);
			assert_eq!(String::from_utf8(stderr).unwrap(), "err-msg\n");
		}

		// 4. Direct exec (shell = false) + Signal delivery + concurrent connections.
		{
			let mut conn_long = UnixStream::connect(&sock).unwrap();
			send_client_req(
				&mut conn_long,
				&DelegatedExecRequest {
					operation_id: op_id.clone(),
					token: token.clone(),
					program: "/bin/sleep".into(),
					args: vec!["30".into()],
					shell: false,
					cwd: "/work/project".into(),
					env: Default::default(),
				},
			);
			// While conn_long is sleeping, a second concurrent connection succeeds immediately.
			let mut conn_fast = UnixStream::connect(&sock).unwrap();
			send_client_req(
				&mut conn_fast,
				&DelegatedExecRequest {
					operation_id: op_id.clone(),
					token: token.clone(),
					program: "/bin/echo".into(),
					args: vec!["concurrent-ok".into()],
					shell: false,
					cwd: "/work/project".into(),
					env: Default::default(),
				},
			);
			let mut out = Vec::new();
			loop {
				match recv_client_frame(&mut conn_fast) {
					DelegatedExecFrame::Stdout { data } => {
						out.extend(STANDARD.decode(data).unwrap())
					}
					DelegatedExecFrame::Exit { exit_code, .. } => {
						assert_eq!(exit_code, 0);
						break;
					}
					_ => {}
				}
			}
			assert_eq!(String::from_utf8(out).unwrap(), "concurrent-ok\n");

			// Send SIGTERM to conn_long and verify it terminates with 128 + SIGTERM.
			send_client_frame(
				&mut conn_long,
				&DelegatedExecFrame::Signal {
					signal: libc::SIGTERM,
				},
			);
			loop {
				if let DelegatedExecFrame::Exit { exit_code, .. } =
					recv_client_frame(&mut conn_long)
				{
					assert_eq!(exit_code, 128 + libc::SIGTERM);
					break;
				}
			}
		}

		// 5. Finish turn -> receipt completed with exit_code 0, socket & token unlinked.
		fs::write(&finish_file, br#"{"exit_code":0}"#).unwrap();
		stop_flag.store(true, Ordering::Relaxed);
		let receipt = server_thread.join().unwrap().unwrap();
		assert_eq!(receipt, json!({"status": "completed", "exit_code": 0}));
		assert!(!sock.exists(), "exec.sock must be removed on turn end");
		assert!(!tok_file.exists(), "turn.token must be removed on turn end");
	}

	#[cfg(target_os = "linux")]
	#[test]
	#[ignore = "requires Linux subreaper isolation (run inside container with --ignored)"]
	fn delegated_server_subreaper_kills_and_reaps_detached_background_descendants() {
		check(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) }).unwrap();
		let tmp = tempfile::tempdir().unwrap();
		let root = tmp.path().join("rootfs");
		fs::create_dir_all(root.join("work")).unwrap();
		fs::create_dir_all(root.join("context")).unwrap();
		let exec_dir = tmp.path().join("exec");
		let ops_dir = tmp.path().join("ops");
		fs::create_dir_all(&ops_dir).unwrap();
		let sock = exec_dir.join("exec.sock");
		let tok_file = exec_dir.join("turn.token");
		let stop_file = ops_dir.join("op.stop");
		let stop_cmd_file = ops_dir.join("op.stop-command");
		let finish_file = ops_dir.join("op.finish");
		let pid_file = root.join("work/bg.pid");
		let op_id = "00000000-0000-0000-0000-000000000456".to_owned();

		let config = ServerConfig {
			operation_id: op_id.clone(),
			rootfs: root.clone(),
			socket_path: sock.clone(),
			token_path: tok_file.clone(),
			proxy: None,
			inspect_downloads: false,
			timeout: Some(Duration::from_secs(30)),
			use_guest_exec: false,
			reap_subreaper: true,
			stop_file: stop_file.clone(),
			stop_command_file: stop_cmd_file,
			finish_file,
		};
		let stop_flag = Arc::new(AtomicBool::new(false));
		let stop_clone = stop_flag.clone();
		let server_thread = std::thread::spawn(move || run_server(config, &stop_clone, || {}));

		let start = Instant::now();
		while !sock.exists() || !tok_file.exists() {
			assert!(start.elapsed() < Duration::from_secs(5));
			sleep(Duration::from_millis(10));
		}
		let token = fs::read_to_string(&tok_file).unwrap();

		// Spawn a detached background process that ignores SIGTERM and records its PID.
		let mut conn = UnixStream::connect(&sock).unwrap();
		send_client_req(
			&mut conn,
			&DelegatedExecRequest {
				operation_id: op_id.clone(),
				token,
				program: format!(
					"(trap '' TERM; setsid sleep 60 </dev/null >/dev/null 2>&1 & echo $! > {})",
					pid_file.display()
				),
				args: vec![],
				shell: true,
				cwd: "/work".into(),
				env: Default::default(),
			},
		);
		loop {
			if let DelegatedExecFrame::Exit { exit_code, .. } = recv_client_frame(&mut conn) {
				assert_eq!(exit_code, 0);
				break;
			}
		}

		let bg_pid: i32 = fs::read_to_string(&pid_file)
			.unwrap()
			.trim()
			.parse()
			.unwrap();
		assert_eq!(
			unsafe { libc::kill(bg_pid, 0) },
			0,
			"detached background process must remain alive during active turn (Q8=A)"
		);

		// End the turn -> subreaper must SIGKILL and reap the detached descendant.
		fs::write(&stop_file, b"").unwrap();
		stop_flag.store(true, Ordering::Relaxed);
		let receipt = server_thread.join().unwrap().unwrap();
		assert_eq!(receipt["status"], json!("stopped"));
		assert!(!sock.exists());
		assert!(!tok_file.exists());
		assert_eq!(
			unsafe { libc::kill(bg_pid, 0) },
			-1,
			"detached background descendant must be SIGKILLed and reaped on turn end"
		);
	}
}
