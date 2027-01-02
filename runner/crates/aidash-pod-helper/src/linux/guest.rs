use super::*;
use crate::filter;

pub fn ceiling() -> Result<u64> {
	match env::var("AIDASH_PROCESS_LIMIT") {
		Ok(s) => limit(&s),
		Err(env::VarError::NotPresent) => limit(std::str::from_utf8(&read(Path::new(
			"/.aidash-helpers/.guard-ready",
		))?)?),
		Err(e) => Err(e.into()),
	}
}
pub fn restrict(n: u64) -> Result<libc::rlimit> {
	let mut r = libc::rlimit {
		rlim_cur: 0,
		rlim_max: 0,
	};
	check(unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut r) })?;
	r.rlim_max = filter::clamp(n, r.rlim_max);
	r.rlim_cur = r.rlim_max;
	check(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &r) })?;
	Ok(r)
}

fn install(r: libc::rlimit, investigation: bool) -> Result<()> {
	#[cfg(target_arch = "x86_64")]
	let abi = filter::X86;
	#[cfg(target_arch = "aarch64")]
	let abi = filter::ARM;
	let mut instructions = filter::program(abi, investigation)
		.into_iter()
		.map(|(code, jt, jf, k)| libc::sock_filter { code, jt, jf, k })
		.collect::<Vec<_>>();
	let program = libc::sock_fprog {
		len: instructions.len().try_into()?,
		filter: instructions.as_mut_ptr(),
	};
	// Kubernetes sets no_new_privs via allowPrivilegeEscalation=false.
	check(unsafe {
		libc::syscall(
			libc::SYS_seccomp,
			libc::SECCOMP_SET_MODE_FILTER,
			0,
			&program,
		) as i32
	})?;
	let mut actual = libc::rlimit {
		rlim_cur: 0,
		rlim_max: 0,
	};
	check(unsafe {
		libc::syscall(
			libc::SYS_prlimit64,
			0,
			libc::RLIMIT_NPROC,
			0usize,
			&mut actual,
		) as i32
	})?;
	ensure!(
		actual.rlim_max == r.rlim_max && actual.rlim_cur == r.rlim_cur,
		"process limit changed"
	);
	let denied = |rc: libc::c_long| {
		rc == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
	};
	ensure!(
		denied(unsafe { libc::syscall(libc::SYS_setrlimit, libc::RLIMIT_NPROC, &r) }),
		"unlocked setrlimit"
	);
	ensure!(
		denied(unsafe { libc::syscall(libc::SYS_prlimit64, 0, libc::RLIMIT_NPROC, &r, 0usize) }),
		"unlocked prlimit64"
	);
	Ok(())
}
fn drop_caps(docker: bool, investigation: bool) -> Result<()> {
	let mask = filter::blocked(docker, investigation);
	for bit in 0..32 {
		if mask & (1 << bit) != 0 {
			check(unsafe { libc::prctl(libc::PR_CAPBSET_DROP, bit, 0, 0, 0) })?
		}
	}
	// v3 header (version,pid), two 32-bit triples (effective, permitted, inheritable).
	let mut header = [0x20080522u32, 0];
	let mut data = [[0u32; 3]; 2];
	check(unsafe {
		libc::syscall(libc::SYS_capget, header.as_mut_ptr(), data.as_mut_ptr()) as i32
	})?;
	for field in &mut data[0] {
		*field &= !mask
	}
	check(unsafe { libc::syscall(libc::SYS_capset, header.as_ptr(), data.as_ptr()) as i32 })?;
	check(unsafe {
		libc::prctl(
			libc::PR_CAP_AMBIENT,
			libc::PR_CAP_AMBIENT_CLEAR_ALL,
			0,
			0,
			0,
		)
	})?;
	check(unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) })?;
	Ok(())
}
fn package_environment(cmd: &mut Command) {
	for (k, v) in [
		("PIP_CACHE_DIR", "pip"),
		("UV_CACHE_DIR", "uv"),
		("npm_config_cache", "npm"),
		("YARN_CACHE_FOLDER", "yarn"),
		("npm_config_store_dir", "pnpm"),
		("GOMODCACHE", "go-mod"),
	] {
		cmd.env(k, format!("/var/cache/aidash-packages/{v}"));
	}
	cmd.env("CARGO_HOME", "/var/lib/aidash-cargo");
}
fn environment(root: &Path, cmd: &mut Command) -> Result<()> {
	let data = read(&root.parent().unwrap().join("environment.json"))?;
	ensure!(data.len() <= 131072, "image environment too large");
	let vars: std::collections::BTreeMap<String, String> = serde_json::from_slice(&data)?;
	cmd.env_clear();
	for (k, v) in vars {
		ensure!(
			!k.is_empty() && !k.contains(['=', '\0']) && !v.contains('\0'),
			"invalid environment"
		);
		if !k.starts_with("AIDASH_")
			&& !k.starts_with("KUBERNETES_")
			&& !matches!(
				k.as_str(),
				"HTTP_PROXY" | "HTTPS_PROXY" | "http_proxy" | "https_proxy" | "NODE_USE_ENV_PROXY"
			) {
			cmd.env(k, v);
		}
	}
	for key in [
		"HTTP_PROXY",
		"HTTPS_PROXY",
		"http_proxy",
		"https_proxy",
		"NO_PROXY",
		"no_proxy",
	] {
		if let Some(v) = env::var_os(key) {
			cmd.env(key, v);
		}
	}
	if env::var_os("HTTPS_PROXY").is_some() {
		cmd.env("NODE_USE_ENV_PROXY", "1");
		let inspect = env::var("AIDASH_INSPECT_DOWNLOADS").as_deref() == Ok("1");
		for (k, v) in crate::package_env::proxy_package_vars(inspect) {
			cmd.env(k, v);
		}
	}
	if env::var_os("AIDASH_POD_PLACEMENT").is_some() {
		package_environment(cmd);
	}
	Ok(())
}
/// Run before any image-controlled program, including shell startup.
/// Mask the package cache shared by the original Space in a private mount
/// namespace. All mounts and the socket filter are mandatory.
fn isolate_tests(root: &Path) -> Result<()> {
	ensure!(
		env::var("AIDASH_DOCKER_ENABLED").as_deref() == Ok("false"),
		"tests require a non-Docker Pod"
	);
	check(unsafe { libc::unshare(libc::CLONE_NEWNS) })?;
	let null = std::ptr::null();
	check(unsafe {
		libc::mount(
			null,
			c"/".as_ptr(),
			null,
			libc::MS_PRIVATE | libc::MS_REC,
			std::ptr::null(),
		)
	})?;
	let packages = root.join("var/cache/aidash-packages");
	directory(&packages)?;
	let target = std::ffi::CString::new(packages.as_os_str().as_encoded_bytes())?;
	check(unsafe {
		libc::mount(
			c"tmpfs".as_ptr(),
			target.as_ptr(),
			c"tmpfs".as_ptr(),
			libc::MS_NOSUID | libc::MS_NODEV,
			std::ptr::null(),
		)
	})?;
	// Verify denial on the running kernel and suppress both streams before
	// entering the image. The supervisor receives only the exit status.
	let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
	ensure!(
		fd == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::EPERM),
		"socket policy not installed"
	);
	let sink = File::options().write(true).open("/dev/null")?;
	for fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
		ensure!(
			unsafe { libc::dup2(sink.as_raw_fd(), fd) } == fd,
			"cannot suppress test output"
		);
	}
	Ok(())
}

pub fn exec(args: &[&str]) -> Result<()> {
	Err(enter(args)?.exec().into())
}
pub(super) fn enter(args: &[&str]) -> Result<Command> {
	let (mut n, mut args) = (ceiling()?, args);
	if let ["--probe-ceiling", s, rest @ ..] = args {
		n = n.min(limit(s)?);
		args = rest
	}
	let limits = restrict(n)?;
	if let ["--mount-namespace", path, rest @ ..] = args {
		let ns = File::open(path)?;
		check(unsafe { libc::setns(ns.as_raw_fd(), libc::CLONE_NEWNS) })?;
		args = rest
	}
	let stage = if let ["--private-files", stage, rest @ ..] = args {
		args = rest;
		Some(Path::new(*stage))
	} else {
		None
	};
	let mut extra_env: Vec<(&str, &str)> = Vec::new();
	while let ["--env", kv, rest @ ..] = args {
		let (k, v) = kv.split_once('=').context("invalid --env")?;
		if !crate::delegated::is_blocked_delegated_env(k) && !v.contains('\0') {
			extra_env.push((k, v));
		}
		args = rest;
	}
	let [
		mode @ ("docker" | "normal" | "investigation"),
		root,
		cwd,
		prog,
		argv @ ..,
	] = args
	else {
		bail!("invalid guest-exec")
	};
	let root = Path::new(root);
	directory(root)?;
	let investigation = *mode == "investigation";
	install(limits, investigation)?;
	if investigation {
		ensure!(stage.is_none(), "private files need normal rights");
		isolate_tests(root)?;
	} else if let Some(stage) = stage {
		ensure!(*mode == "normal", "private files need normal rights");
		layer::private_files(root, stage)?;
	}
	let mut cmd = Command::new(prog);
	cmd.args(argv);
	if prog.starts_with("/.aidash-acp/") {
		// The supervisor already constructed a clean, gateway-only environment.
		// Do not merge any image-provided startup variables or credentials.
		cmd.env_clear();
		package_environment(&mut cmd);
		for name in [
			"HOME",
			"PATH",
			"XDG_STATE_HOME",
			"XDG_CACHE_HOME",
			"HTTP_PROXY",
			"HTTPS_PROXY",
			"NO_PROXY",
			"NODE_USE_ENV_PROXY",
			"CODEX_CONFIG",
			"ANTHROPIC_BASE_URL",
			"ANTHROPIC_CUSTOM_HEADERS",
			"OPENAI_BASE_URL",
			"OPENAI_API_KEY",
			"AGY_ACP_ENABLE_GATEWAY_AUTH",
			"GOOGLE_GEMINI_BASE_URL",
			"GEMINI_API_BASE_URL",
		] {
			if let Some(value) = env::var_os(name) {
				cmd.env(name, value);
			}
		}
		if env::var_os("HTTPS_PROXY").is_some() {
			let inspect = env::var("AIDASH_INSPECT_DOWNLOADS").as_deref() == Ok("1");
			for (k, v) in crate::package_env::proxy_package_vars(inspect) {
				cmd.env(k, v);
			}
		}
	} else {
		environment(root, &mut cmd)?;
		for (k, v) in extra_env {
			cmd.env(k, v);
		}
	}
	let (allowed_base, is_absolute_allowed) = if *cwd == "/work" || cwd.starts_with("/work/") {
		("/work", true)
	} else if *cwd == "/context" || cwd.starts_with("/context/") {
		("/context", true)
	} else {
		("/work", false)
	};
	ensure!(
		(is_absolute_allowed || !cwd.starts_with('/')) && !cwd.split('/').any(|p| p == ".."),
		"invalid cwd"
	);
	let fds = fs::read_dir("/proc/self/fd")?
		.map(|e| Ok(e?.file_name().to_string_lossy().parse::<i32>()?))
		.collect::<Result<Vec<_>>>()?;
	std::os::unix::fs::chroot(root)?;
	env::set_current_dir("/")?;
	let base_dir = Path::new(allowed_base);
	directory(base_dir)?;
	if !is_absolute_allowed
		&& let Some((kind, id)) = cwd.split_once('/')
		&& matches!(kind, "threads" | "duties")
		&& uuid::Uuid::parse_str(id).is_ok_and(|n| n.to_string() == id)
	{
		mkdir(&base_dir.join(kind))?;
		mkdir(&base_dir.join(cwd))?;
	}
	let target = if is_absolute_allowed {
		Path::new(cwd).canonicalize()?
	} else {
		base_dir.join(cwd).canonicalize()?
	};
	ensure!(target.starts_with(base_dir), "cwd escapes allowed root");
	env::set_current_dir(target)?;
	ensure!(env::current_dir()?.starts_with(base_dir), "cwd moved");
	drop_caps(*mode == "docker", investigation)?;
	for fd in fds {
		if fd > 2
			&& unsafe { libc::close(fd) } < 0
			&& io::Error::last_os_error().raw_os_error() != Some(libc::EBADF)
		{
			return Err(io::Error::last_os_error().into());
		}
	}
	Ok(cmd)
}
