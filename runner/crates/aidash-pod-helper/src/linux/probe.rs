use super::*;
use std::os::fd::FromRawFd;
const FORK_PROBE_LIMIT: u64 = 64;
fn denied(n: u64) -> Result<bool> {
	ensure!(
		(1..=FORK_PROBE_LIMIT).contains(&n),
		"invalid fork probe limit"
	);
	let (read, write) = io::pipe()?;
	let mut children = Vec::with_capacity(65);
	let mut denied = false;
	for _ in 0..=n {
		// Single-threaded guest. Each child only waits for pipe EOF and exits.
		match unsafe { libc::fork() } {
			-1 => {
				denied = io::Error::last_os_error().raw_os_error() == Some(libc::EAGAIN);
				break;
			}
			0 => unsafe {
				libc::close(write.as_raw_fd());
				libc::read(read.as_raw_fd(), (&mut 0u8 as *mut u8).cast(), 1);
				libc::_exit(0)
			},
			pid => children.push(pid),
		}
	}
	drop(write);
	for pid in children {
		check(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) })?
	}
	Ok(denied)
}
fn write_test(dir: &str) -> &'static str {
	let p = Path::new(dir).join(format!(".aidash-admission-{}", std::process::id()));
	match File::options()
		.write(true)
		.create_new(true)
		.mode(0o600)
		.open(&p)
	{
		Ok(_) => {
			let _ = fs::remove_file(p);
			"writable"
		}
		Err(e) if matches!(e.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT)) => "full",
		Err(_) => "denied",
	}
}
// PID 1 is the trusted bootstrap, which stays outside the guest and
// disables dumping just like the control process before it reads stdin.
fn control_environ_blocked(pid: u32) -> bool {
	["environ", "mem"].iter().all(|file| {
		File::open(format!("/proc/{pid}/{file}")).is_err_and(|error| {
			matches!(
				error.kind(),
				io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
			)
		})
	})
}
fn user(docker: bool) -> Result<Value> {
	let status = fs::read_to_string("/proc/self/status")?;
	let field = |k: &str| {
		status
			.lines()
			.filter_map(|l| l.split_once(':'))
			.find(|(key, _)| *key == k)
			.map(|(_, v)| v.trim())
			.context("missing status")
	};
	let mut caps = json!({});
	for key in ["CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb"] {
		caps[key] = json!(u64::from_str_radix(field(key)?, 16)?)
	}
	let mut r = libc::rlimit {
		rlim_cur: 0,
		rlim_max: 0,
	};
	check(unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut r) })?;
	let higher = libc::rlimit {
		rlim_max: r.rlim_max.checked_add(1).context("unbounded")?,
		..r
	};
	let unraiseable = unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &higher) } < 0;
	let locked = unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &r) } < 0
		&& io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
	let raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_RAW, libc::IPPROTO_ICMP) };
	if raw >= 0 {
		drop(unsafe { OwnedFd::from_raw_fd(raw) })
	}
	let blocked = unsafe { libc::unshare(libc::CLONE_NEWUSER) } < 0
		&& io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
	let root = write_test("/");
	let fork = if !docker && (1..=FORK_PROBE_LIMIT).contains(&r.rlim_cur) {
		Some(denied(r.rlim_cur)?)
	} else {
		None
	};
	let mut uts = std::mem::MaybeUninit::<libc::utsname>::uninit();
	check(unsafe { libc::uname(uts.as_mut_ptr()) })?;
	let uts = unsafe { uts.assume_init() };
	let kernel = unsafe { std::ffi::CStr::from_ptr(uts.release.as_ptr()) }.to_str()?;
	Ok(json!({
		"uid":unsafe{libc::getuid()},
		"kernel":kernel,
		"no_new_privs":field("NoNewPrivs")?.parse::<u32>()?,
		"caps":caps,
		"process_limit":[r.rlim_cur,r.rlim_max],
		"process_limit_locked":locked,
		"process_limit_unraiseable":unraiseable,
		"fork_denied":fork,
		"raw_socket":raw>=0,
		"system_absent":fs::symlink_metadata("/scratch-system").is_err_and(|e|e.kind()==io::ErrorKind::NotFound),
		"user_namespace_blocked":blocked,
		"control_environ_blocked":control_environ_blocked(1),
		"proc_root_blocked":fs::read_link("/proc/1/root").is_err_and(|e|e.kind()==io::ErrorKind::PermissionDenied),
		"service_account_absent":!Path::new("/var/run/secrets/kubernetes.io/serviceaccount/token").try_exists()?,
		"root_writable":root=="writable",
		"root_full":root=="full",
		"helpers_read_only":write_test("/.aidash-helpers")!="writable"
	}))
}
// Docker admission sends only the fixed 16-byte canary challenge to the two
// isolation listeners. Both direct and gateway routes must be checked.
fn docker_control(t: &Value) -> Result<()> {
	use std::net::Ipv4Addr;
	let ip = |k: &str| {
		t[k]["address"]
			.as_str()
			.context("address")?
			.parse::<Ipv4Addr>()
			.context("invalid IPv4 address")
	};
	let gateway = ip("gateway")?;
	let key = network::nonce(t["nonce"].as_str().context("nonce")?)?;
	let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_RAW, libc::IPPROTO_RAW) };
	check(fd)?;
	let _socket = unsafe { OwnedFd::from_raw_fd(fd) };
	check(unsafe {
		libc::setsockopt(
			fd,
			libc::IPPROTO_IP,
			libc::IP_HDRINCL,
			(&1i32 as *const i32).cast(),
			4,
		)
	})?;
	for (dest, port) in [
		(
			ip("peer")?,
			u16::try_from(t["udp_port"].as_u64().context("udp port")?)?,
		),
		(ip("node")?, network::target(&t["node"])?.port()),
	] {
		let mut packet = [0u8; 44];
		packet[..12].copy_from_slice(&[0x45, 0, 0, 44, 0, 1, 0, 0, 64, 17, 0, 0]);
		packet[12..16].copy_from_slice(&gateway.octets());
		packet[16..20].copy_from_slice(&dest.octets());
		let mut sum = packet[..20]
			.chunks_exact(2)
			.map(|b| u16::from_be_bytes([b[0], b[1]]) as u32)
			.sum::<u32>();
		while sum > 65535 {
			sum = (sum & 65535) + (sum >> 16)
		}
		packet[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
		packet[20] = 192;
		packet[22..24].copy_from_slice(&port.to_be_bytes());
		packet[25] = 24;
		packet[28..].copy_from_slice(&key);
		for route in [dest, gateway] {
			let address = libc::sockaddr_in {
				sin_family: libc::AF_INET as _,
				sin_port: port.to_be(),
				sin_addr: libc::in_addr {
					s_addr: u32::from_ne_bytes(route.octets()),
				},
				sin_zero: [0; 8],
			};
			ensure!(
				unsafe {
					libc::sendto(
						fd,
						packet.as_ptr().cast(),
						44,
						0,
						(&raw const address).cast(),
						std::mem::size_of_val(&address) as _,
					)
				} == 44,
				"canary delivery failed"
			);
		}
	}
	Ok(())
}
fn isolated_user_fork(mode: &str, root: &str) -> Result<Value> {
	// Run the lowered-ceiling fork probe in a forked child so gVisor's
	// exec-level shared LimitSet is not permanently lowered to FORK_PROBE_LIMIT
	// on the live Task Pod container (#2131). Map the pipe writer onto stdout
	// (fd 1) before guest::enter because guest::enter closes every fd > 2.
	let (mut read, write) = io::pipe()?;
	match unsafe { libc::fork() } {
		-1 => Err(io::Error::last_os_error().into()),
		0 => {
			drop(read);
			let outcome = (|| -> Result<Vec<u8>> {
				let write_fd = write.as_raw_fd();
				if write_fd != libc::STDOUT_FILENO {
					check(unsafe { libc::dup2(write_fd, libc::STDOUT_FILENO) })?;
					drop(write);
				} else {
					std::mem::forget(write);
				}
				let limit = FORK_PROBE_LIMIT.to_string();
				let entry = ["--probe-ceiling", &limit, mode, root, ".", "probe"];
				guest::enter(&entry)?;
				check(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) })?;
				let result = user(mode == "docker")?;
				Ok(serde_json::to_vec(&result)?)
			})();
			match outcome {
				Ok(bytes) => {
					let mut stdout = io::stdout();
					let ok = stdout.write_all(&bytes).is_ok() && stdout.flush().is_ok();
					unsafe { libc::_exit(if ok { 0 } else { 1 }) }
				}
				Err(err) => {
					eprintln!("{err:#}");
					unsafe { libc::_exit(1) }
				}
			}
		}
		pid => {
			drop(write);
			let mut buf = Vec::new();
			let read_res = read.read_to_end(&mut buf);
			let mut status: libc::c_int = 0;
			check(unsafe { libc::waitpid(pid, &mut status, 0) })?;
			read_res?;
			ensure!(
				libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
				"isolated user-fork probe failed"
			);
			Ok(serde_json::from_slice(&buf)?)
		}
	}
}

pub fn run(args: &[&str]) -> Result<()> {
	if let ["image-volume", mount] = args {
		let info = fs::read_to_string("/proc/self/mountinfo")?;
		ensure!(
			info.lines().any(|line| {
				let mut fields = line.split_whitespace();
				fields.nth(4) == Some(*mount)
					&& fields
						.next()
						.is_some_and(|opts| opts.split(',').any(|v| v == "ro"))
			}),
			"missing read-only image volume"
		);
		return Ok(());
	}
	let [mode, root, kind, rest @ ..] = args else {
		bail!("invalid probe")
	};
	if *kind == "user-fork" && rest.is_empty() {
		let result = isolated_user_fork(mode, root)?;
		println!("{result}");
		return Ok(());
	}
	let entry = [*mode, *root, ".", "probe"];
	guest::enter(&entry)?;
	check(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) })?;
	let docker = *mode == "docker";
	let result = match (*kind, rest) {
		("user", []) => user(docker)?,
		("packages", []) => packages()?,
		("network", [targets]) => {
			let t = serde_json::from_str(targets)?;
			let mut r = network::report(&t)?;
			if docker {
				docker_control(&t)?
			}
			r["raw_sent"] = json!(docker);
			r
		}
		_ => bail!("invalid probe kind"),
	};
	println!("{result}");
	Ok(())
}

/// Exercise a real maintainer script without touching the image's dpkg database,
/// user accounts or installed files. The package contains only its control files.
fn packages() -> Result<Value> {
	let dir = tempfile::tempdir_in("/tmp")?;
	let root = dir.path();
	fs::set_permissions(root, fs::Permissions::from_mode(0o711))?;
	let script = r#"set -eu
cd "$1"
mkdir -p pkg/DEBIAN db/updates db/info db/triggers
touch db/status
cat >pkg/DEBIAN/control <<'CONTROL'
Package: aidash-install-probe
Version: 1
Architecture: all
Maintainer: Aidash <probe@localhost>
Description: Offline Execution Pod installation probe
CONTROL
cat >pkg/DEBIAN/postinst <<'POST'
#!/bin/sh
set -eu
cd "$PROBE_ROOT"
mkdir -p accounts/etc/default output
cp /etc/passwd /etc/group accounts/etc/
useradd --prefix "$PROBE_ROOT/accounts" --system --user-group --no-create-home --no-log-init aidash-probe
uid=$(awk -F: '$1 == "aidash-probe" {print $3}' accounts/etc/passwd)
gid=$(awk -F: '$1 == "aidash-probe" {print $3}' accounts/etc/group)
test "$uid" -gt 0 && test "$gid" -gt 0
chown "$uid:$gid" output
setpriv --reuid "$uid" --regid "$gid" --clear-groups /bin/sh -ec 'id -u >output/uid; id -g >output/gid'
POST
chmod 755 pkg/DEBIAN/postinst
dpkg-deb --build pkg fixture.deb
PROBE_ROOT="$1" dpkg --admindir="$1/db" --log="$1/log" --no-triggers --install fixture.deb
"#;
	let install = Command::new("/bin/sh")
		.args(["-c", script, "sh"])
		.arg(root)
		.env_clear()
		.env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
		.stdout(std::process::Stdio::null())
		.status();
	let account_id = |name: &str| -> Option<u32> {
		fs::read_to_string(root.join("accounts/etc").join(name))
			.ok()?
			.lines()
			.find_map(|line| {
				let mut fields = line.strip_prefix("aidash-probe:")?.split(':');
				fields.nth(1)?.parse().ok().filter(|id| *id != 0)
			})
	};
	let created = account_id("passwd").zip(account_id("group"));
	let switched = created.is_some_and(|(uid, gid)| {
		let output = root.join("output");
		let owned = |m: &fs::Metadata| m.uid() == uid && m.gid() == gid;
		output
			.symlink_metadata()
			.is_ok_and(|m| m.is_dir() && owned(&m))
			&& [("uid", uid), ("gid", gid)].iter().all(|(name, id)| {
				let file = output.join(name);
				file.symlink_metadata()
					.is_ok_and(|m| m.is_file() && owned(&m))
					&& read(&file).is_ok_and(|s| s == format!("{id}\n").as_bytes())
			})
	});
	let installed = install.is_ok_and(|s| s.success());
	dir.close()?;
	Ok(json!({"installed":installed,"user_created":created.is_some(),"user_switch":switched}))
}

#[test]
#[ignore = "requires a disposable Debian guest with root and dpkg"]
fn offline_install_creates_and_switches_user() -> Result<()> {
	let accounts = || ["/etc/passwd", "/etc/group"].map(|file| fs::read(file).unwrap());
	let before = accounts();
	assert_eq!(
		packages()?,
		json!({"installed":true, "user_created":true, "user_switch":true})
	);
	assert_eq!(accounts(), before);
	Ok(())
}
