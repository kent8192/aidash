use super::*;
pub fn runtime() -> String {
	setting("AIDASH_RUNSC_ROOT", "/run/containerd/runsc/k8s.io")
}
pub fn namespace() -> String {
	setting("AIDASH_SANDBOX_NAMESPACE", "aidash-sandbox")
}
pub fn ctr() -> Result<String> {
	binary("AIDASH_CTR_BINARY", "/usr/bin/ctr")
}
fn binary(k: &str, d: &str) -> Result<String> {
	let s = setting(k, d);
	ensure!(Path::new(&s).is_absolute(), "absolute binary required");
	Ok(s)
}
pub fn runsc_list(seconds: u64) -> Result<Vec<u8>> {
	let mut cmd = Command::new(binary("AIDASH_RUNSC_BINARY", "/usr/local/bin/runsc")?);
	cmd.arg(format!("--root={}", runtime()))
		.args(["list", "--quiet"]);
	run(&mut cmd, seconds)
}
pub fn label(s: &str) -> bool {
	!s.is_empty()
		&& s.len() <= 63
		&& !s.starts_with('-')
		&& !s.ends_with('-')
		&& s.bytes()
			.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
pub fn image(s: &str) -> Result<()> {
	let (name, hash) = s.split_once('@').map_or((s, None), |(a, b)| (a, Some(b)));
	ensure!(
		name.len() <= 512
			&& name.starts_with(|c: char| c.is_ascii_alphanumeric())
			&& name.split('/').all(|part| !part.is_empty()
				&& part != "."
				&& part != ".."
				&& part
					.bytes()
					.all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))),
		"invalid image"
	);
	if let Some(h) = hash {
		digest(h.strip_prefix("sha256:").context("image digest")?)?;
	}
	Ok(())
}
pub fn v2(r: &V) -> bool {
	r["protocol"] == "aidash-runner/2"
}
pub struct Execution<'a> {
	pub cid: &'a str,
	pub area: &'a str,
	pub pod: &'a str,
	pub request: &'a V,
}
pub enum Runsc {
	State,
	Pause,
	Resume,
	Delete,
}
impl<'a> Execution<'a> {
	pub fn new(r: &'a V) -> Result<Self> {
		let cid = digest(field(r, "container_id")?)?;
		let pod = uuid(field(r, "pod_uid")?)?;
		let area = uuid(field(r, "area_id")?)?;
		number(r, "epoch")?;
		image(field(r, "image")?)?;
		ensure!(label(&namespace()), "invalid namespace");
		if v2(r) {
			let name = field(r, "pod_name")?
				.strip_prefix("scratch-")
				.context("scratch name")?;
			ensure!(
				name.len() == 48
					&& name
						.bytes()
						.all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
					&& name.starts_with(&area.replace('-', ""))
					&& matches!(r["container_name"].as_str(), Some("helpers" | "execution")),
				"invalid scratch execution identity"
			)
		}
		Ok(Self {
			cid,
			pod,
			area,
			request: r,
		})
	}
	pub fn runsc(&self, action: Runsc) -> Result<Vec<u8>> {
		self.runsc_with_timeout(action, 15)
	}
	pub fn runsc_with_timeout(&self, action: Runsc, seconds: u64) -> Result<Vec<u8>> {
		let mut cmd = Command::new(binary("AIDASH_RUNSC_BINARY", "/usr/local/bin/runsc")?);
		cmd.arg(format!("--root={}", runtime()));
		match action {
			Runsc::State => cmd.args(["state", self.cid]),
			Runsc::Pause => cmd.args(["pause", self.cid]),
			Runsc::Resume => cmd.args(["resume", self.cid]),
			Runsc::Delete => cmd.args(["delete", "--force", self.cid]),
		};
		run(&mut cmd, seconds)
	}
	pub fn state(&self) -> Result<V> {
		self.state_with_timeout(15)
	}
	pub fn state_with_timeout(&self, seconds: u64) -> Result<V> {
		let state: V = serde_json::from_slice(&self.runsc_with_timeout(Runsc::State, seconds)?)?;
		ensure!(
			state["id"] == self.cid
				&& state["annotations"]["io.kubernetes.cri.image-name"] == self.request["image"]
				&& matches!(
					state["status"].as_str(),
					Some("created" | "running" | "paused" | "stopped")
				),
			"sandbox binding mismatch"
		);
		Ok(state)
	}
	pub fn validate(&self) -> Result<V> {
		self.validate_with_timeout(15)
	}
	pub fn validate_with_timeout(&self, seconds: u64) -> Result<V> {
		let info: V = serde_json::from_slice(&run(
			Command::new(ctr()?).args(["-n", "k8s.io", "containers", "info", self.cid]),
			seconds,
		)?)?;
		let l = &info["Labels"];
		let name = field(l, "io.kubernetes.pod.name")?;
		let container = field(l, "io.kubernetes.container.name")?;
		let pod_ns = field(l, "io.kubernetes.pod.namespace")?;
		if pod_ns != namespace() {
			return Err(GuardError::ForeignNamespace(pod_ns.to_owned()));
		}
		ensure!(
			info["ID"] == self.cid
				&& info["Runtime"]["Name"] == "io.containerd.runsc.v1"
				&& l["io.kubernetes.pod.uid"] == self.pod
				&& if v2(self.request) {
					self.request["pod_name"] == name && self.request["container_name"] == container
				} else {
					(name.starts_with("operation-") && container == "execution")
						|| (container == "stage"
							&& (self.request["action"] == "terminate"
								|| (self.request.get("action").is_none()
									&& self.request["terminated"] == true))
							&& self.request["container_name"] == "stage"
							&& name.strip_prefix("operation-") == Some(self.area))
				},
			"sandbox binding mismatch"
		);
		self.state_with_timeout(seconds)
	}
}
pub fn identity(pid: u64) -> Result<(String, bool)> {
	ensure!(pid > 1 && pid <= i32::MAX as u64, "invalid pid");
	let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
	let mut parts = stat
		.rsplit_once(')')
		.context("process identity")?
		.1
		.split_whitespace();
	let zombie = parts.next() == Some("Z");
	Ok((parts.nth(18).context("start time")?.into(), zombie))
}
pub fn gone(r: &V) -> Result<bool> {
	let (Some(pid), Some(start)) = (r["sentry_pid"].as_u64(), r["sentry_start"].as_str()) else {
		return Ok(false);
	};
	ensure!(!start.is_empty(), "invalid sentry start");
	Ok(optional(identity(pid))?.is_none_or(|(s, z)| s != start || z))
}
#[cfg(target_os = "linux")]
pub fn kill(pid: u64, start: &str, sentry: bool) -> Result<()> {
	use rustix::{event::*, process::*};
	ensure!(pid > 1 && pid <= i32::MAX as u64, "invalid pid");
	let fd = match pidfd_open(
		Pid::from_raw(pid as i32).context("pid")?,
		PidfdFlags::empty(),
	) {
		Err(rustix::io::Errno::SRCH) if !sentry => return Ok(()),
		fd => fd?,
	};
	ensure!(identity(pid)?.0 == start, "process identity changed");
	if sentry {
		let binaries: Vec<String> = serde_json::from_str(&setting(
			"AIDASH_SENTRY_BINARIES",
			r#"["/usr/local/bin/runsc","/usr/local/bin/gvisor-bin/gvisor_sentry"]"#,
		))?;
		let exe = fs::metadata(format!("/proc/{pid}/exe"))?;
		ensure!(
			binaries.iter().any(
				|b| fs::metadata(b).is_ok_and(|m| m.dev() == exe.dev() && m.ino() == exe.ino())
			),
			"sentry identity changed"
		)
	}
	pidfd_send_signal(&fd, Signal::KILL)?;
	let mut fds = [PollFd::new(&fd, PollFlags::IN)];
	poll(
		&mut fds,
		Some(&Timespec {
			tv_sec: 15,
			tv_nsec: 0,
		}),
	)?;
	ensure!(
		fds[0].revents().contains(PollFlags::IN),
		"termination unconfirmed"
	);
	Ok(())
}
#[cfg(not(target_os = "linux"))]
pub fn kill(_: u64, _: &str, _: bool) -> Result<()> {
	bail!("Linux pidfd required")
}
