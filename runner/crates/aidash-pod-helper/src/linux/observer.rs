use super::*;
use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask};
use std::{
	collections::{BTreeSet, HashMap},
	os::fd::FromRawFd,
};
fn excluded(p: &Path) -> bool {
	matches!(
		p.to_str(),
		Some(
			"scratch"
				| "work" | "proc"
				| "sys" | "dev"
				| "tmp" | ".aidash-helpers"
				| "var/lib/docker"
		)
	)
}
struct Tree<'a> {
	root: &'a Path,
	fd: Inotify,
	paths: HashMap<WatchDescriptor, PathBuf>,
}
impl<'a> Tree<'a> {
	fn new(root: &'a Path) -> Result<Self> {
		let mut tree = Self {
			root,
			fd: Inotify::init()?,
			paths: HashMap::new(),
		};
		tree.scan(Path::new(""), &mut None)?;
		Ok(tree)
	}
	fn scan(&mut self, path: &Path, added: &mut Option<&mut BTreeSet<PathBuf>>) -> Result<()> {
		let mut dir = open(self.root)?;
		for c in path.components() {
			let p = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(c);
			dir = open(&p)?;
			ensure!(dir.metadata()?.is_dir(), "watch directory replaced");
		}
		let p = format!("/proc/self/fd/{}", dir.as_raw_fd());
		let wd = self.fd.watches().add(
			&p,
			WatchMask::CREATE
				| WatchMask::MOVED_TO
				| WatchMask::DELETE
				| WatchMask::MOVED_FROM
				| WatchMask::ATTRIB
				| WatchMask::CLOSE_WRITE
				| WatchMask::ONLYDIR,
		)?;
		self.paths.insert(wd, path.into());
		for entry in fs::read_dir(p)? {
			let e = entry?;
			let child = path.join(e.file_name());
			if excluded(&child) {
				continue;
			}
			if let Some(set) = added {
				set.insert(child.clone());
			}
			if e.file_type()?.is_dir() {
				self.scan(&child, added)?
			}
		}
		Ok(())
	}
	fn drain(&mut self, state: &Path, active: &[(String, String)]) -> Result<()> {
		let mut buffer = [0; 65536];
		for _ in 0..32 {
			let events = match self.fd.read_events(&mut buffer) {
				Ok(e) => e,
				Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
				Err(e) => return Err(e.into()),
			};
			let (mut added, mut removed, mut modified) =
				(BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
			for e in events {
				if e.mask.contains(EventMask::Q_OVERFLOW) {
					changes::log(state, changes::event(active, None))?;
					*self = Self::new(self.root)?;
					return Ok(());
				}
				if e.mask.contains(EventMask::IGNORED) {
					self.paths.remove(&e.wd);
					continue;
				}
				let (Some(parent), Some(name)) = (self.paths.get(&e.wd), e.name) else {
					continue;
				};
				let p = parent.join(name);
				if excluded(&p) {
					continue;
				}
				if e.mask.intersects(EventMask::CREATE | EventMask::MOVED_TO) {
					if e.mask.contains(EventMask::ISDIR)
						&& let Err(err) = self.scan(&p, &mut Some(&mut added))
						&& !err.downcast_ref::<io::Error>().is_some_and(|e| {
							matches!(
								e.raw_os_error(),
								Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
							)
						}) {
						return Err(err);
					}
					added.insert(p);
				} else if e.mask.intersects(EventMask::DELETE | EventMask::MOVED_FROM) {
					if e.mask.contains(EventMask::ISDIR) {
						for (wd, _) in self.paths.extract_if(|_, v| v.starts_with(&p)) {
							if let Err(e) = self.fd.watches().remove(wd)
								&& e.raw_os_error() != Some(libc::EINVAL)
							{
								return Err(e.into());
							}
						}
					}
					removed.insert(p);
				} else {
					modified.insert(p);
				}
			}
			if !(added.is_empty() && removed.is_empty() && modified.is_empty()) {
				changes::log(
					state,
					changes::event(
						active,
						Some(json!({"added":added,"removed":removed,"modified":modified})),
					),
				)?
			}
		}
		Ok(())
	}
}
fn listener(p: &Path) -> Result<OwnedFd> {
	remove(p)?;
	let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
	addr.sun_family = libc::AF_UNIX as _;
	let bytes = p.as_os_str().as_encoded_bytes();
	ensure!(bytes.len() < addr.sun_path.len(), "socket path too long");
	for (a, b) in addr.sun_path.iter_mut().zip(bytes) {
		*a = *b as _
	}
	let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
	check(fd)?;
	let owned = unsafe { OwnedFd::from_raw_fd(fd) };
	check(unsafe {
		libc::bind(
			fd,
			(&raw const addr).cast(),
			std::mem::size_of_val(&addr) as _,
		)
	})?;
	fs::set_permissions(p, fs::Permissions::from_mode(0o600))?;
	check(unsafe { libc::listen(fd, 128) })?;
	Ok(owned)
}
fn observe(state: &Path, root: &Path) -> Result<()> {
	let socket = listener(&state.join("change-observer.sock"))?;
	let mut tree = Tree::new(root)?;
	let mut clients: HashMap<i32, (OwnedFd, Option<(String, String)>)> = HashMap::new();
	atomic(
		&state.join("change-tracker.json"),
		0o600,
		json!({"pod_uid":uid()?,"started_at":now()})
			.to_string()
			.as_bytes(),
	)?;
	loop {
		let mut poll = [socket.as_raw_fd(), tree.fd.as_raw_fd()]
			.into_iter()
			.chain(clients.keys().copied())
			.map(|fd| libc::pollfd {
				fd,
				events: libc::POLLIN,
				revents: 0,
			})
			.collect::<Vec<_>>();
		check(unsafe { libc::poll(poll.as_mut_ptr(), poll.len() as _, 1000) })?;
		let active = clients
			.values()
			.filter_map(|v| v.1.clone())
			.collect::<Vec<_>>();
		tree.drain(state, &active)?;
		if poll[0].revents != 0 {
			let fd = unsafe {
				libc::accept4(
					socket.as_raw_fd(),
					std::ptr::null_mut(),
					std::ptr::null_mut(),
					libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
				)
			};
			check(fd)?;
			clients.insert(fd, (unsafe { OwnedFd::from_raw_fd(fd) }, None));
		}
		for item in &poll[2..] {
			if item.revents == 0 {
				continue;
			}
			let fd = item.fd;
			let mut data = [0u8; 4096];
			let n = unsafe { libc::recv(fd, data.as_mut_ptr().cast(), data.len(), 0) };
			if n > 0
				&& clients[&fd].1.is_none()
				&& let Ok(pair) = serde_json::from_slice(&data[..n as usize])
				&& unsafe { libc::send(fd, b"+".as_ptr().cast(), 1, libc::MSG_NOSIGNAL) } == 1
			{
				clients.get_mut(&fd).unwrap().1 = Some(pair)
			} else {
				clients.remove(&fd);
			}
		}
	}
}
fn usage(state: &Path, n: u64) -> Result<()> {
	let mem = fs::read_to_string("/proc/meminfo")?;
	let bytes = |key: &str| -> Result<u64> {
		Ok(mem
			.lines()
			.find_map(|l| l.strip_prefix(key))
			.and_then(|s| s.split_whitespace().next())
			.context("missing memory stats")?
			.parse::<u64>()?
			* 1024)
	};
	let total = bytes("MemTotal:")?;
	let mut threads = 0;
	for e in fs::read_dir("/proc")? {
		let e = e?;
		if e.file_name().to_string_lossy().parse::<u32>().is_ok()
			&& let Ok(s) = fs::read_to_string(e.path().join("status"))
			&& let Some(count) = s.lines().find_map(|l| l.strip_prefix("Threads:"))
		{
			threads += count.trim().parse::<u64>()?
		}
	}
	atomic(&state.join("pod-usage.json"),0o600,json!({"memory_bytes":total-bytes("MemAvailable:")?,"memory_limit":total,"threads":threads,"sampled_at":now(),"process_limit":n,"pod_uid":uid()?}).to_string().as_bytes())
}
pub fn serve(state: &'static Path, root: &Path, n: u64) {
	std::thread::spawn(move || {
		loop {
			if let Err(e) = usage(state, n) {
				eprintln!("{e}")
			}
			sleep(Duration::from_secs(1))
		}
	});
	let mut delay = 1;
	loop {
		if let Err(e) = observe(state, root) {
			let _ = remove(&state.join("change-tracker.json"));
			if let Err(err) = changes::log(state, json!({"gap":e.to_string()})) {
				eprintln!("{err}")
			}
			sleep(Duration::from_secs(delay));
			delay = (delay * 2).min(60);
		}
	}
}

#[test]
fn kernel_events_respect_exclusions() -> Result<()> {
	let state = tempfile::tempdir()?;
	let root = tempfile::tempdir()?;
	let root = root.path().canonicalize()?;
	fs::create_dir(root.join("work"))?;
	let mut tree = Tree::new(&root)?;
	fs::write(root.join("work/private"), "hidden")?;
	fs::write(root.join("file"), "content")?;
	fs::remove_file(root.join("file"))?;
	tree.drain(state.path(), &[("op".into(), "run".into())])?;
	let data = fs::read_to_string(state.path().join("changes.jsonl"))?;
	let row: Value = serde_json::from_str(data.lines().next().context("missing change")?)?;
	assert_eq!(
		row["changes"],
		json!({"added":["file"],"modified":["file"],"removed":["file"]})
	);
	assert_eq!(row["run_id"], "run");
	Ok(())
}
