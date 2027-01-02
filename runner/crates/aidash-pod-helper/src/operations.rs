use super::*;
use aidash_runner_protocol::job::{DELEGATED_EXEC_SOCKET_PATH, DELEGATED_EXEC_TOKEN_PATH};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
	io::{Seek, SeekFrom},
	os::unix::fs::FileTypeExt,
	process::{Command, Stdio},
};
pub fn base() -> PathBuf {
	"/scratch-system".into()
}
pub fn validate(id: &str) -> Result<()> {
	let base = id.strip_suffix(".left").unwrap_or(id);
	ensure!(
		uuid::Uuid::parse_str(base)?.to_string() == base,
		"canonical operation UUID required"
	);
	Ok(())
}
pub fn path(id: &str, suffix: &str) -> PathBuf {
	let dir = if matches!(suffix, "stdout" | "stderr") {
		"operation-output"
	} else {
		"operations"
	};
	base().join(dir).join(format!("{id}.{suffix}"))
}
pub fn claim(id: &str, owner: Option<&str>) -> Result<bool> {
	validate(id)?;
	let dir = base().join("operations");
	mkdir(&dir)?;
	let mut f = tempfile::NamedTempFile::new_in(&dir)?;
	if let Some(uid) = owner {
		f.write_all(uid.as_bytes())?
	}
	f.as_file().sync_all()?;
	let target = path(id, "started");
	match fs::hard_link(f.path(), &target) {
		Ok(()) => {
			File::open(dir)?.sync_all()?;
			Ok(true)
		}
		Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
			let Some(uid) = owner else { return Ok(false) };
			let mut data = vec![];
			regular(&target)?.take(512).read_to_end(&mut data)?;
			Ok(data == uid.as_bytes())
		}
		Err(e) => Err(e.into()),
	}
}
pub fn start(pid: u32) -> Result<u64> {
	#[cfg(target_os = "linux")]
	{
		Ok(fs::read_to_string(format!("/proc/{pid}/stat"))?
			.rsplit_once(')')
			.and_then(|(_, fields)| fields.split_whitespace().nth(19))
			.context("missing process start time")?
			.parse()?)
	}
	#[cfg(not(target_os = "linux"))]
	{
		bail!("cannot verify Linux process {pid} on this platform")
	}
}
fn state(id: &str, stop: bool) -> Result<Value> {
	let p = path(id, "running");
	let absent = json!({"running":false});
	if !p.try_exists()? && !stop {
		return Ok(absent);
	}
	let marker: Value = serde_json::from_reader(regular(&p)?.take(8192))?;
	let pid = u32::try_from(marker["pid"].as_u64().context("invalid pid")?)?;
	ensure!(pid > 1 && pid <= i32::MAX as u32, "invalid pid");
	if marker["pod_uid"] != env::var("AIDASH_POD_UID")? {
		ensure!(!stop, "wrong pod");
		return Ok(absent);
	}
	#[cfg(target_os = "linux")]
	let fd = if stop {
		Some(rustix::process::pidfd_open(
			rustix::process::Pid::from_raw(pid as i32).context("pid")?,
			rustix::process::PidfdFlags::empty(),
		)?)
	} else {
		None
	};
	if !start(pid).is_ok_and(|s| marker["start_time"] == s) {
		ensure!(!stop, "supervisor identity changed");
		return Ok(absent);
	}
	#[cfg(target_os = "linux")]
	if let Some(fd) = fd {
		rustix::process::pidfd_send_signal(fd, rustix::process::Signal::USR1)?
	}
	#[cfg(not(target_os = "linux"))]
	if stop {
		bail!("stop requires pidfd")
	}
	Ok(json!({"running":true,"supervisor":marker}))
}
/// The saved result, or null when there is none. A result that cannot be read
/// is an error, so a caller never takes it for a missing one.
fn result(path: &Path) -> Result<Value> {
	if !path.try_exists()? {
		return Ok(Value::Null);
	}
	let mut b = vec![];
	regular(path)?.take(65537).read_to_end(&mut b)?;
	ensure!(b.len() <= 65536, "command result exceeds the limit");
	Ok(serde_json::from_slice(&b)?)
}
fn chunk(id: &str, stream: &str, offset: Option<u64>, limit: u64) -> Result<Value> {
	ensure!(
		matches!(stream, "stdout" | "stderr") && (1..=262144).contains(&limit),
		"invalid operation output"
	);
	let mut f = regular(&path(id, stream))?;
	f.lock_shared()?;
	let size = f.metadata()?.len();
	let offset = offset.unwrap_or_else(|| size.saturating_sub(limit));
	f.seek(SeekFrom::Start(offset))?;
	let mut data = vec![];
	f.take(limit).read_to_end(&mut data)?;
	let next = offset + data.len() as u64;
	Ok(json!({"data":STANDARD.encode(data),"next_offset":next,"size":size,"eof":next>=size}))
}
fn batch(uid: &str, mut remaining: u64) -> Result<Value> {
	pod(uid)?;
	ensure!(remaining <= 4 << 20, "invalid Background output budget");
	let mut out = json!({});
	for (id, q) in input(4 << 20)?.as_object().context("invalid operations")? {
		let read = (|| -> Result<Value> {
			validate(id)?;
			if q["claim"] == true && claim(id, Some(uid))? {
				return Ok(json!({"claimed":true}));
			}
			let receipt = result(&path(id, "json"))?;
			let mut row = state(id, false)?;
			row["result"] = receipt;
			row["output"] = json!({});
			for stream in ["stdout", "stderr"] {
				if remaining == 0 || !path(id, stream).try_exists()? {
					continue;
				}
				let offset = q["offsets"][stream].as_u64().context("missing offset")?;
				let data = chunk(id, stream, Some(offset), remaining.min(256 << 10))?;
				remaining -= data["next_offset"].as_u64().unwrap() - offset;
				row["output"][stream] = data;
			}
			Ok(row)
		})();
		out[id] = read.unwrap_or_else(|e| json!({"error":e.to_string()}));
	}
	Ok(out)
}
fn python(mode: &str, uid: &str) -> Result<Value> {
	pod(uid)?;
	let mut child = Command::new(env::current_exe()?)
		.args([
			"guest-exec",
			mode,
			"/scratch-system/image-root/rootfs",
			".",
			"python3",
			"-c",
			"import sys; sys.exit(0 if sys.version_info >= (3, 8) else 1)",
		])
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.spawn()?;
	let start = Instant::now();
	while start.elapsed() < Duration::from_secs(15) {
		if let Some(status) = child.try_wait()? {
			return Ok(json!({"available":status.success()}));
		}
		sleep(Duration::from_millis(20))
	}
	child.kill()?;
	child.wait()?;
	Ok(json!({"available":false}))
}
/// Leave a stop request that the supervisor finds, also one that starts later.
fn touch(id: &str, request: &str) -> Result<()> {
	File::options()
		.write(true)
		.create(true)
		.truncate(false)
		.mode(0o600)
		.custom_flags(libc::O_NOFOLLOW)
		.open(path(id, request))?;
	Ok(())
}
pub fn run(args: &[&str]) -> Result<()> {
	let v = match args {
		["results", uid, budget] => batch(uid, budget.parse()?)?,
		["room", uid] => {
			pod(uid)?;
			let v: Value = serde_json::from_reader(regular(&base().join("pod-usage.json"))?)?;
			ensure!(
				v["pod_uid"] == *uid
					&& (0.0..=3.0)
						.contains(&(now() - v["sampled_at"].as_f64().context("sample time")?)),
				"no current sample for this allocation"
			);
			v
		}
		["python-check", mode, uid] => python(mode, uid)?,
		["delegated-ready", id, uid] => {
			pod(uid)?;
			validate(id)?;
			if path(id, "json").try_exists()? {
				json!({"ready": false, "ended": true})
			} else {
				let running = state(id, false)?["running"] == true;
				let sock_ok = Path::new(DELEGATED_EXEC_SOCKET_PATH)
					.symlink_metadata()
					.is_ok_and(|m| m.file_type().is_socket());
				let tok_ok = Path::new(DELEGATED_EXEC_TOKEN_PATH)
					.symlink_metadata()
					.is_ok_and(|m| m.is_file());
				json!({"ready": running && sock_ok && tok_ok})
			}
		}
		["finish-delegated", id, uid, exit_code] => {
			pod(uid)?;
			validate(id)?;
			let code: i32 = exit_code.parse()?;
			atomic(
				&path(id, "finish"),
				0o600,
				json!({"exit_code": code}).to_string().as_bytes(),
			)?;
			let _ = state(id, true);
			json!({"ok": true})
		}
		[op, id, rest @ ..] => {
			validate(id)?;
			match (*op, rest) {
				("result" | "command-result", []) => result(&path(id, "json"))?,
				("running", []) => state(id, false)?,
				("output" | "log", [stream, offset, n]) => chunk(
					id,
					stream,
					if *offset == "tail" {
						None
					} else {
						Some(offset.parse()?)
					},
					n.parse()?,
				)?,
				("claim", [] | [_] | [_, "recover"]) => {
					let uid = env::var("AIDASH_POD_UID")?;
					pod(rest.first().copied().unwrap_or(&uid))?;
					let created = claim(id, Some(&uid))?;
					if created || rest.len() == 1 {
						touch(id, "stop")?
					}
					json!({"created":created})
				}
				("stop" | "stop-command" | "forget", [] | [_]) => {
					if let Some(uid) = rest.first() {
						pod(uid)?
					}
					if *op == "stop" {
						touch(id, op)?;
						state(id, true)?;
					} else if *op == "stop-command" {
						// The supervisor also watches what the command left running, so
						// only it can tell whether there is still a command to stop.
						touch(id, op)?;
						ensure!(state(id, false)?["running"] == true, "no supervisor");
					} else {
						for suffix in [
							"started",
							"running",
							"running.new",
							"new",
							"json",
							"stdout",
							"stderr",
							"finish",
						] {
							if let Err(e) = fs::remove_file(path(id, suffix))
								&& e.kind() != io::ErrorKind::NotFound
							{
								return Err(e.into());
							}
						}
					}
					return Ok(());
				}
				_ => bail!("invalid operation"),
			}
		}
		_ => bail!("invalid arguments"),
	};
	println!("{v}");
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_runner_proof::{sign_receipt, verify_receipt};

	#[test]
	fn only_an_absent_result_reads_as_null() {
		let dir = tempfile::tempdir().unwrap();
		let saved = dir.path().join("saved.json");
		assert_eq!(result(&saved).unwrap(), Value::Null);
		std::fs::write(&saved, "{").unwrap();
		assert!(result(&saved).is_err());
		assert!(result(dir.path()).is_err());
		std::fs::write(&saved, r#"{"status":"completed"}"#).unwrap();
		assert_eq!(result(&saved).unwrap(), json!({"status":"completed"}));
	}

	/// `running` parses the signed marker and prints it again. The parser's default
	/// float mode moved the last digit of this timestamp, which broke the proof.
	#[test]
	fn a_signed_timestamp_survives_reading_it_back() {
		let mut marker = json!({"running_at":1797929580.3049757_f64});
		marker["auth"] = json!(sign_receipt(&marker, b"key"));
		let read: Value = serde_json::from_str(&marker.to_string()).unwrap();
		assert_eq!(read, marker);
		assert!(verify_receipt(&read, b"key"));
	}
}
