//! `acp-auth` container lifecycle subcommands (`idle`, `terminate-all`),
//! delegated Unix-socket execution client (`forward-exec` and `sh`/`bash`/`zsh`
//! multicall), and Antigravity `PreToolUse` guard (`agy-pre-tool-hook`) (ADR 0298).

#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};
use std::{
	env,
	error::Error,
	ffi::{CStr, OsString},
	fs::OpenOptions,
	io::{self, Read, Write},
	os::unix::fs::OpenOptionsExt,
	path::{Path, PathBuf},
};

use aidash_acp::{
	antigravity_auth::zeroize_and_unlink_at,
	beneath::DIRECTORY,
	delegated::{
		MAX_HOOK_INPUT_BYTES, ShellMulticall, evaluate_pre_tool_hook, filter_delegated_env,
		parse_shell_multicall,
	},
};
use aidash_runner_protocol::job::{
	DELEGATED_EXEC_SOCKET_PATH, DELEGATED_EXEC_TOKEN_PATH, DelegatedExecFrame,
	DelegatedExecRequest, MAX_DELEGATED_EXEC_FRAME_BYTES, decode_delegated_frame,
	encode_delegated_frame,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, chmodat, openat, statat, unlinkat};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::UnixStream,
	signal::unix::{SignalKind, signal},
	sync::mpsc,
};

const MAX_TOKEN_FILE_BYTES: u64 = 4096;
const STDIN_CHUNK_BYTES: usize = 32 * 1024;
#[cfg(target_os = "linux")]
const TERMINATE_DEADLINE: Duration = Duration::from_secs(5);

/// `aidash-acp idle`: PID 1 entrypoint for the `acp-auth` container.
/// Reaps orphaned children on `SIGCHLD` and exits 0 cleanly on `SIGTERM` / `SIGINT`.
pub(crate) async fn run_idle() -> Result<(), Box<dyn Error>> {
	let mut sigchld = signal(SignalKind::child())?;
	let mut sigterm = signal(SignalKind::terminate())?;
	let mut sigint = signal(SignalKind::interrupt())?;
	reap_zombies();
	loop {
		tokio::select! {
			_ = sigchld.recv() => reap_zombies(),
			_ = sigterm.recv() => break,
			_ = sigint.recv() => break,
		}
	}
	reap_zombies();
	Ok(())
}

fn reap_zombies() {
	while let Ok(Some(_)) = rustix::process::wait(rustix::process::WaitOptions::NOHANG) {}
}

/// `aidash-acp terminate-all`: kill every process other than PID 1 and self, confirm none
/// remain (fail-closed if any survive), then safely wipe sensitive directories and zeroize
/// token files before unlinking.
pub(crate) fn run_terminate_all() -> Result<(), Box<dyn Error>> {
	#[cfg(target_os = "linux")]
	{
		let proc_root = env::var_os("AIDASH_ACP_PROC_DIR")
			.map(PathBuf::from)
			.unwrap_or_else(|| PathBuf::from("/proc"));
		kill_all_except_init_and_self(&proc_root, TERMINATE_DEADLINE)?;
	}
	for dir in [
		"/var/lib/aidash-acp/home",
		"/var/lib/aidash-acp/session",
		"/run/aidash-acp",
		"/tmp",
	] {
		let path = Path::new(dir);
		let zeroize_all_small = dir == "/var/lib/aidash-acp/home" || dir == "/run/aidash-acp";
		wipe_directory_contents(path, zeroize_all_small)?;
	}
	Ok(())
}

#[cfg(target_os = "linux")]
fn kill_all_except_init_and_self(
	proc_root: &Path,
	timeout: Duration,
) -> Result<(), Box<dyn Error>> {
	use rustix::process::{Pid, Signal, kill_process};

	let self_pid = std::process::id();
	let deadline = Instant::now() + timeout;
	loop {
		let survivors = list_other_pids(proc_root, self_pid)?;
		if survivors.is_empty() {
			return Ok(());
		}
		for &raw_pid in &survivors {
			if let Ok(pid_i32) = i32::try_from(raw_pid)
				&& let Some(pid) = Pid::from_raw(pid_i32)
			{
				let _ = kill_process(pid, Signal::KILL);
			}
		}
		if Instant::now() >= deadline {
			let remaining = list_other_pids(proc_root, self_pid)?;
			if remaining.is_empty() {
				return Ok(());
			}
			return Err(format!(
				"terminate-all failed: {} process(es) survived SIGKILL",
				remaining.len()
			)
			.into());
		}
		std::thread::sleep(Duration::from_millis(50));
	}
}

#[cfg(target_os = "linux")]
fn list_other_pids(proc_root: &Path, self_pid: u32) -> io::Result<Vec<u32>> {
	let mut pids = Vec::new();
	for entry in std::fs::read_dir(proc_root)? {
		let entry = entry?;
		let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
			continue;
		};
		let Ok(pid) = name.parse::<u32>() else {
			continue;
		};
		if pid <= 1 || pid == self_pid {
			continue;
		}
		// A process that is already a zombie waiting for PID 1 reap cannot run user code,
		// but we still include non-zombies and wait for PID 1 (`idle`) to reap zombies too.
		pids.push(pid);
	}
	Ok(pids)
}

/// Should this file be zero-overwritten before unlink?
fn should_zeroize_file(name: &CStr, size: u64, zeroize_all_small: bool) -> bool {
	if zeroize_all_small && size <= (1 << 20) {
		return true;
	}
	let lower = name.to_string_lossy().to_ascii_lowercase();
	lower.contains("token") || lower.contains("credential") || lower.contains("secret")
}

/// Remove every entry inside `root` without following symlinks, keeping `root` itself intact.
/// Missing directories are ignored cleanly.
pub(crate) fn wipe_directory_contents(root: &Path, zeroize_all_small: bool) -> io::Result<()> {
	let dir_fd = match rustix::fs::open(root, DIRECTORY, Mode::empty()) {
		Ok(fd) => fd,
		Err(rustix::io::Errno::NOENT) => return Ok(()),
		Err(err) => return Err(err.into()),
	};
	wipe_dir_fd(&dir_fd, zeroize_all_small)
}

fn wipe_dir_fd(dir_fd: &std::os::fd::OwnedFd, zeroize_all_small: bool) -> io::Result<()> {
	let _ = rustix::fs::fchmod(dir_fd, Mode::from_raw_mode(0o700));
	let dup = openat(dir_fd, ".", DIRECTORY, Mode::empty())?;
	let mut names = Vec::new();
	for entry in Dir::read_from(&dup)? {
		let entry = entry?;
		let bytes = entry.file_name().to_bytes();
		if bytes == b"." || bytes == b".." {
			continue;
		}
		names.push(entry.file_name().to_owned());
	}
	for name in names {
		let st = match statat(dir_fd, &name, AtFlags::SYMLINK_NOFOLLOW) {
			Ok(st) => st,
			Err(rustix::io::Errno::NOENT) => continue,
			Err(err) => return Err(err.into()),
		};
		match FileType::from_raw_mode(st.st_mode) {
			FileType::Directory => {
				let child = match openat(dir_fd, &name, DIRECTORY, Mode::empty()) {
					Ok(fd) => fd,
					Err(rustix::io::Errno::ACCESS) => {
						let _ =
							chmodat(dir_fd, &name, Mode::from_raw_mode(0o700), AtFlags::empty());
						openat(dir_fd, &name, DIRECTORY, Mode::empty())?
					}
					Err(rustix::io::Errno::NOENT) => continue,
					Err(err) => return Err(err.into()),
				};
				wipe_dir_fd(&child, zeroize_all_small)?;
				drop(child);
				match unlinkat(dir_fd, &name, AtFlags::REMOVEDIR) {
					Ok(()) | Err(rustix::io::Errno::NOENT) => {}
					Err(err) => return Err(err.into()),
				}
			}
			FileType::RegularFile => {
				let size = u64::try_from(st.st_size).unwrap_or(0);
				if should_zeroize_file(&name, size, zeroize_all_small) {
					zeroize_and_unlink_at(dir_fd, &name)?;
				} else {
					match unlinkat(dir_fd, &name, AtFlags::empty()) {
						Ok(()) | Err(rustix::io::Errno::NOENT) => {}
						Err(err) => return Err(err.into()),
					}
				}
			}
			_ => match unlinkat(dir_fd, &name, AtFlags::empty()) {
				Ok(()) | Err(rustix::io::Errno::NOENT) => {}
				Err(err) => return Err(err.into()),
			},
		}
	}
	Ok(())
}

/// `aidash-acp agy-pre-tool-hook`: Antigravity `PreToolUse` hook enforcing `search_web`
/// toggle and `/work` + `/context` path/symlink confinement.
///
/// Follows Antigravity's documented `PreToolUse` contract: exit `0` and emit strict
/// protojson (`{"decision":"allow"}` or `{"decision":"deny","reason":"..."}`) on stdout,
/// because `agy` treats non-zero exit codes in user `hooks.json` as execution failures
/// that fail open.
pub(crate) fn run_agy_pre_tool_hook() -> Result<i32, Box<dyn Error>> {
	let mut input = Vec::new();
	io::stdin()
		.lock()
		.take((MAX_HOOK_INPUT_BYTES + 1) as u64)
		.read_to_end(&mut input)?;
	let allow_search_web = env::var("AIDASH_ACP_ALLOW_SEARCH_WEB").as_deref() == Ok("1");
	let work_dir = env::var_os("AIDASH_ACP_WORK_DIR")
		.map(PathBuf::from)
		.unwrap_or_else(|| PathBuf::from("/work"));
	let context_dir = env::var_os("AIDASH_ACP_CONTEXT_DIR")
		.map(PathBuf::from)
		.unwrap_or_else(|| PathBuf::from("/context"));
	let decision = if input.len() > MAX_HOOK_INPUT_BYTES {
		aidash_acp::delegated::PreToolDecision::Deny("PreToolUse hook input too large".to_owned())
	} else {
		evaluate_pre_tool_hook(&input, allow_search_web, &work_dir, &context_dir)
	};
	if let aidash_acp::delegated::PreToolDecision::Deny(ref reason) = decision {
		eprintln!("{reason}");
	}
	let mut stdout = io::stdout().lock();
	serde_json::to_writer(&mut stdout, &decision.to_agy_json())?;
	stdout.write_all(b"\n")?;
	stdout.flush()?;
	Ok(0)
}

/// `aidash-acp forward-exec [--cwd <dir>] -- <program> [args...]`.
pub(crate) async fn run_forward_exec(args: &[OsString]) -> Result<i32, Box<dyn Error>> {
	let mut cwd: Option<String> = None;
	let mut i = 0;
	while i < args.len() {
		let Some(arg) = args[i].to_str() else {
			return Err("invalid non-UTF8 option before `--`".into());
		};
		if arg == "--" {
			i += 1;
			break;
		}
		if arg == "--cwd" {
			let value = args
				.get(i + 1)
				.ok_or("`--cwd` requires a directory argument")?
				.to_string_lossy()
				.into_owned();
			cwd = Some(value);
			i += 2;
			continue;
		}
		if let Some(value) = arg.strip_prefix("--cwd=") {
			cwd = Some(value.to_owned());
			i += 1;
			continue;
		}
		return Err(format!("unexpected forward-exec option `{arg}`").into());
	}
	let program = args
		.get(i)
		.ok_or("forward-exec requires a program after `--`")?
		.to_string_lossy()
		.into_owned();
	let rest: Vec<String> = args[i + 1..]
		.iter()
		.map(|arg| arg.to_string_lossy().into_owned())
		.collect();
	let cwd = cwd.unwrap_or_else(default_cwd);
	forward_over_socket(program, rest, false, cwd).await
}

/// Multicall entrypoint when `argv[0]` is `sh`, `bash`, or `zsh`.
pub(crate) async fn run_shell_multicall(
	shell_name: &str,
	args: &[OsString],
) -> Result<i32, Box<dyn Error>> {
	let current_exe = env::current_exe()
		.map(|path| path.canonicalize().unwrap_or(path))
		.unwrap_or_else(|_| PathBuf::from("/usr/local/bin/aidash-acp"));
	match parse_shell_multicall(shell_name, args, &current_exe) {
		ShellMulticall::PreToolHook => run_agy_pre_tool_hook(),
		ShellMulticall::ForwardExec { cwd, program, args } => {
			forward_over_socket(program, args, false, cwd).await
		}
		ShellMulticall::Delegated {
			program,
			args,
			shell,
		} => forward_over_socket(program, args, shell, default_cwd()).await,
	}
}

fn default_cwd() -> String {
	env::current_dir()
		.map(|path| path.to_string_lossy().into_owned())
		.unwrap_or_else(|_| "/work".to_owned())
}

fn read_exec_token(path: &Path) -> io::Result<String> {
	let file = OpenOptions::new()
		.read(true)
		.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
		.open(path)?;
	if !file.metadata()?.is_file() {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			"delegated exec token is not a regular file",
		));
	}
	let mut raw = String::new();
	file.take(MAX_TOKEN_FILE_BYTES + 1)
		.read_to_string(&mut raw)?;
	if raw.len() as u64 > MAX_TOKEN_FILE_BYTES {
		return Err(io::Error::new(
			io::ErrorKind::InvalidData,
			"delegated exec token exceeds maximum size",
		));
	}
	let token = raw.trim().to_owned();
	if token.is_empty() {
		return Err(io::Error::new(
			io::ErrorKind::InvalidData,
			"delegated exec token is empty",
		));
	}
	Ok(token)
}

async fn forward_over_socket(
	program: String,
	args: Vec<String>,
	shell: bool,
	cwd: String,
) -> Result<i32, Box<dyn Error>> {
	let socket_path = env::var_os("AIDASH_ACP_EXEC_SOCKET")
		.filter(|v| !v.is_empty())
		.map(PathBuf::from)
		.unwrap_or_else(|| PathBuf::from(DELEGATED_EXEC_SOCKET_PATH));
	let token_path = env::var_os("AIDASH_ACP_EXEC_TOKEN_FILE")
		.filter(|v| !v.is_empty())
		.map(PathBuf::from)
		.unwrap_or_else(|| PathBuf::from(DELEGATED_EXEC_TOKEN_PATH));
	let operation_id = env::var("AIDASH_ACP_OPERATION_ID")
		.ok()
		.filter(|v| !v.trim().is_empty())
		.ok_or("AIDASH_ACP_OPERATION_ID is required for delegated execution")?;
	let token = read_exec_token(&token_path)?;
	let filtered_env = filter_delegated_env(env::vars());
	let request = DelegatedExecRequest {
		operation_id,
		token,
		program,
		args,
		shell,
		cwd,
		env: filtered_env,
	};

	let stream = UnixStream::connect(&socket_path).await?;
	let (mut reader, mut writer) = stream.into_split();
	let handshake = encode_delegated_frame(&request)?;
	writer.write_all(&handshake).await?;
	writer.flush().await?;

	let (tx, mut rx) = mpsc::channel::<DelegatedExecFrame>(32);

	// Writer task: serializes outgoing Stdin / StdinEof / Signal frames onto the socket.
	let writer_task = tokio::spawn(async move {
		while let Some(frame) = rx.recv().await {
			let Ok(encoded) = encode_delegated_frame(&frame) else {
				break;
			};
			if writer.write_all(&encoded).await.is_err() {
				break;
			}
			if writer.flush().await.is_err() {
				break;
			}
		}
	});

	// Stdin pump task: streams stdin chunks as base64 frames, ending with StdinEof.
	let tx_stdin = tx.clone();
	let stdin_task = tokio::spawn(async move {
		let mut stdin = tokio::io::stdin();
		let mut buf = vec![0u8; STDIN_CHUNK_BYTES];
		loop {
			match stdin.read(&mut buf).await {
				Ok(0) => {
					let _ = tx_stdin.send(DelegatedExecFrame::StdinEof).await;
					break;
				}
				Ok(n) => {
					let data = STANDARD.encode(&buf[..n]);
					if tx_stdin
						.send(DelegatedExecFrame::Stdin { data })
						.await
						.is_err()
					{
						break;
					}
				}
				Err(_) => {
					let _ = tx_stdin.send(DelegatedExecFrame::StdinEof).await;
					break;
				}
			}
		}
	});

	// Signal pump task: forwards SIGINT (2) and SIGTERM (15) to the remote process.
	let tx_sig = tx;
	let signal_task = tokio::spawn(async move {
		let Ok(mut sigint) = signal(SignalKind::interrupt()) else {
			return;
		};
		let Ok(mut sigterm) = signal(SignalKind::terminate()) else {
			return;
		};
		loop {
			let sig = tokio::select! {
				Some(()) = sigint.recv() => 2,
				Some(()) = sigterm.recv() => 15,
				else => break,
			};
			if tx_sig
				.send(DelegatedExecFrame::Signal { signal: sig })
				.await
				.is_err()
			{
				break;
			}
		}
	});

	// Read stdout/stderr/exit frames from the execution container.
	let mut stdout = tokio::io::stdout();
	let mut stderr = tokio::io::stderr();
	let exit_code = loop {
		let mut len_buf = [0u8; 4];
		if let Err(err) = reader.read_exact(&mut len_buf).await {
			stdin_task.abort();
			signal_task.abort();
			writer_task.abort();
			return Err(format!("delegated exec connection closed before Exit: {err}").into());
		}
		let len = u32::from_be_bytes(len_buf) as usize;
		if len == 0 || len > MAX_DELEGATED_EXEC_FRAME_BYTES {
			stdin_task.abort();
			signal_task.abort();
			writer_task.abort();
			return Err("delegated exec frame exceeds size bound".into());
		}
		let mut payload = vec![0u8; len];
		reader.read_exact(&mut payload).await?;
		let frame: DelegatedExecFrame = decode_delegated_frame(&payload)?;
		match frame {
			DelegatedExecFrame::Stdout { data } => {
				let bytes = STANDARD.decode(&data)?;
				stdout.write_all(&bytes).await?;
				stdout.flush().await?;
			}
			DelegatedExecFrame::Stderr { data } => {
				let bytes = STANDARD.decode(&data)?;
				stderr.write_all(&bytes).await?;
				stderr.flush().await?;
			}
			DelegatedExecFrame::Exit { exit_code, error } => {
				if let Some(error) = error
					&& !error.is_empty()
				{
					stderr.write_all(error.as_bytes()).await?;
					if !error.ends_with('\n') {
						stderr.write_all(b"\n").await?;
					}
					stderr.flush().await?;
				}
				break exit_code;
			}
			DelegatedExecFrame::Stdin { .. }
			| DelegatedExecFrame::StdinEof
			| DelegatedExecFrame::Signal { .. } => {}
		}
	};

	stdin_task.abort();
	signal_task.abort();
	writer_task.abort();
	let _ = stdout.flush().await;
	let _ = stderr.flush().await;
	Ok(exit_code)
}

#[cfg(test)]
mod tests {
	use std::fs;
	use std::os::unix::fs::symlink;

	use super::*;

	#[test]
	fn wipe_directory_contents_zeroizes_tokens_and_preserves_root() {
		let dir = tempfile::tempdir().unwrap();
		let outside = tempfile::tempdir().unwrap();
		let outside_file = outside.path().join("keep.txt");
		fs::write(&outside_file, "must survive").unwrap();

		let nested = dir.path().join(".gemini/antigravity-cli");
		fs::create_dir_all(&nested).unwrap();
		let token = nested.join("antigravity-oauth-token");
		fs::write(&token, r#"{"access_token":"secret"}"#).unwrap();
		symlink(outside.path(), dir.path().join("escape-link")).unwrap();

		wipe_directory_contents(dir.path(), true).unwrap();

		assert!(dir.path().is_dir());
		assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
		assert_eq!(fs::read_to_string(&outside_file).unwrap(), "must survive");
	}
}
