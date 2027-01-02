//! The Pod this process runs in.

use std::{env, fs::DirBuilder, io, net::SocketAddr, os::unix::fs::DirBuilderExt, path::PathBuf};

use tokio::signal::unix::{SignalKind, signal};

/// Where the image and its volumes are.
pub(crate) struct Directories {
	pub(crate) adapters: PathBuf,
	/// Ephemeral HOME, private to the turn or the sign-in job.
	pub(crate) profile: PathBuf,
	pub(crate) session: PathBuf,
	/// The agent's Scratch Space.
	pub(crate) work: PathBuf,
	pub(crate) context: PathBuf,
	pub(crate) temp: PathBuf,
	/// Optional private staging root (`0o700`, outside guest reach) on the same mount as
	/// `stage_work` (ADR 0295 H-R5-02).
	pub(crate) stage_root: Option<PathBuf>,
	pub(crate) stage_work: Option<PathBuf>,
}

impl Directories {
	pub(crate) fn from_env() -> io::Result<Self> {
		let directory = |variable: &str, default: &str| {
			let path = env::var_os(variable).map_or_else(|| default.into(), PathBuf::from);
			DirBuilder::new()
				.mode(0o700)
				.recursive(true)
				.create(&path)?;
			path.canonicalize()
		};
		let optional_dir = |variable: &str| -> io::Result<Option<PathBuf>> {
			let Some(raw) = env::var_os(variable).filter(|v| !v.is_empty()) else {
				return Ok(None);
			};
			let path = PathBuf::from(raw);
			DirBuilder::new()
				.mode(0o700)
				.recursive(true)
				.create(&path)?;
			Ok(Some(path.canonicalize()?))
		};
		Ok(Self {
			adapters: directory(
				"AIDASH_ACP_ADAPTERS_DIR",
				"/opt/aidash/adapters/node_modules/.bin",
			)?,
			profile: directory("AIDASH_ACP_PROFILE_DIR", "/profile")?,
			session: directory("AIDASH_ACP_SESSION_DIR", "/session")?,
			work: directory("AIDASH_ACP_WORK_DIR", "/work")?,
			context: directory("AIDASH_ACP_CONTEXT_DIR", "/context")?,
			temp: directory("AIDASH_ACP_TEMP_DIR", "/tmp")?,
			stage_root: optional_dir("AIDASH_ACP_STAGE_ROOT")?,
			stage_work: optional_dir("AIDASH_ACP_STAGE_WORK_DIR")?,
		})
	}
}

/// The Deployment's CONNECT proxy to the vendors.
pub(crate) fn proxy() -> Result<Option<String>, &'static str> {
	env::var_os("AIDASH_ACP_HTTPS_PROXY")
		.map(|value| {
			value
				.to_str()
				.and_then(|value| value.strip_prefix("http://"))
				.and_then(|address| address.parse::<SocketAddr>().ok())
				.filter(|address| address.port() != 0)
				.map(|address| format!("http://{address}"))
				.ok_or("invalid ACP HTTPS proxy")
		})
		.transpose()
}

/// Completes when this process is asked to end. The signals are caught from the
/// call on.
pub(crate) fn termination() -> io::Result<impl Future<Output = ()>> {
	let mut terminate = signal(SignalKind::terminate())?;
	let mut interrupt = signal(SignalKind::interrupt())?;
	Ok(async move {
		tokio::select! {
			_ = terminate.recv() => {}
			_ = interrupt.recv() => {}
		}
	})
}

/// Keep the agent, which runs as the same user, from reading the control token
/// out of this process.
pub(crate) fn conceal_memory() -> io::Result<()> {
	#[cfg(target_os = "linux")]
	rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)?;
	Ok(())
}
