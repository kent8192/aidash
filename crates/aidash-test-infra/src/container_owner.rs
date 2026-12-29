//! Give each test process a distinct Docker scope before its first create request.
//! The watcher owns the read end of a pipe. Even SIGKILL closes the writer.

use reinhardt::test::testcontainers::{ContainerRequest, GenericImage, ImageExt};
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};

const OWNER_LABEL: &str = "org.aidash.test-owner";
static OWNER: OnceLock<Owner> = OnceLock::new();

struct Owner {
	id: String,
	watcher: Mutex<Option<Child>>,
}

impl Owner {
	fn start() -> Self {
		let id = uuid::Uuid::new_v4().to_string();
		let mut command = Command::new("python3");
		// A runner may cancel the entire test process group.
		#[cfg(unix)]
		{
			use std::os::unix::process::CommandExt;
			command.process_group(0);
		}
		let mut watcher = command
			.args(["-I", "-c", include_str!("reap_containers.py")])
			.arg(format!("{OWNER_LABEL}={id}"))
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.spawn()
			.expect("start test container watcher");
		// Fail before provisioning if the interpreter could not start the watcher.
		let mut ready = [0];
		watcher
			.stdout
			.take()
			.unwrap()
			.read_exact(&mut ready)
			.expect("test container watcher ready");
		assert_eq!(ready, [b'+']);
		Self {
			id,
			watcher: Mutex::new(Some(watcher)),
		}
	}
}

/// Label a local fixture before starting it, including isolated and restartable services.
pub fn owned_image(
	image: impl Into<ContainerRequest<GenericImage>>,
) -> ContainerRequest<GenericImage> {
	let owner = OWNER.get_or_init(Owner::start);
	image.into().with_label(OWNER_LABEL, &owner.id)
}

/// Only the external CLI transfers ownership, after its state file is durable.
/// A standalone start lives until explicit stop. The shell runner also supplies
/// its PID so a killed shell cannot strand the partition's services.
pub fn transfer_to_runner() -> std::io::Result<()> {
	let mut guard = OWNER
		.get()
		.expect("started test services")
		.watcher
		.lock()
		.unwrap();
	let child = guard.as_mut().unwrap();
	let pipe = child.stdin.as_mut().unwrap();
	if let Ok(pid) = std::env::var("AIDASH_TEST_ENV_OWNER_PID") {
		let pid = pid
			.parse::<std::num::NonZeroU32>()
			.map_err(std::io::Error::other)?;
		writeln!(pipe, "runner {pid}")?;
		// The watcher must outlive this short-lived CLI.
		guard.take();
	} else {
		writeln!(pipe, "transfer")?;
		let mut child = guard.take().unwrap();
		let status = child.wait()?;
		if !status.success() {
			return Err(std::io::Error::other(format!(
				"test container handoff failed: {status}"
			)));
		}
	}
	Ok(())
}

pub(crate) fn finish() {
	if let Some(owner) = OWNER.get()
		&& let Ok(mut guard) = owner.watcher.lock()
		&& let Some(mut child) = guard.take()
	{
		// Wait for synchronous teardown on normal exit. A broken pipe also
		// triggers the independent cleanup path.
		let _ = child.stdin.as_mut().unwrap().write_all(b"finish\n");
		match child.wait() {
			Ok(status) if status.success() => {}
			result => eprintln!("test container cleanup failed for {}: {result:?}", owner.id),
		}
	}
}
