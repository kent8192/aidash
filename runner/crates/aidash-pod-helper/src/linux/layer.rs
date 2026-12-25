use super::*;
use crate::checkpoint::{digest, metadata, safe, special};
use sha2::{Digest, Sha256};
use std::{ffi::CString, os::unix::fs::symlink};
const CACHE: &str = "/space-base";

fn dirs(base: &Path, relative: &str) -> Result<PathBuf> {
	safe(Path::new(relative))?;
	let mut p = base.to_owned();
	for part in relative.split('/') {
		p.push(part);
		mkdir(&p)?
	}
	Ok(p)
}
fn mount(source: &str, target: &Path, options: Option<String>) -> Result<()> {
	directory(target)?;
	let dest = CString::new(target.as_os_str().as_encoded_bytes())?;
	let src = CString::new(source)?;
	let opts = options.map(CString::new).transpose()?;
	let flags = if opts.is_some() {
		0
	} else {
		libc::MS_BIND
			| if matches!(source, "/proc" | "/dev") {
				libc::MS_REC
			} else {
				0
			}
	};
	for attempt in 0..3 {
		let rc = unsafe {
			libc::mount(
				src.as_ptr(),
				dest.as_ptr(),
				if opts.is_some() {
					c"overlay".as_ptr()
				} else {
					std::ptr::null()
				},
				flags,
				opts.as_ref()
					.map_or(std::ptr::null(), |v| v.as_ptr().cast()),
			)
		};
		if rc == 0 {
			return Ok(());
		}
		if attempt == 2 {
			return Err(io::Error::last_os_error())
				.with_context(|| format!("mount {}", target.display()));
		}
		sleep(Duration::from_secs(1))
	}
	unreachable!()
}
pub fn runtime(root: &Path) -> Result<()> {
	directory(root)?;
	let apt = root.join("etc/apt/apt.conf.d");
	if apt.try_exists()? {
		directory(&apt)?;
		atomic(
			&apt.join("99-aidash-sandbox"),
			0o644,
			&b"APT::Sandbox::User \"root\";\n"[..],
		)?
	}
	let run = dirs(root, "run/aidash")?;
	fs::set_permissions(run, fs::Permissions::from_mode(0o700))?;
	for (src, dst) in [
		("/proc", "proc"),
		("/dev", "dev"),
		("/tmp", "tmp"),
		("/scratch-system/scratch", "scratch"),
		("/scratch-system/scratch", "work"),
		("/.aidash-helpers", ".aidash-helpers"),
		("/docker-storage", "var/lib/docker"),
	] {
		if src == "/docker-storage" && env::var("AIDASH_DOCKER_ENABLED").as_deref() != Ok("true") {
			continue;
		}
		mount(src, &dirs(root, dst)?, None)?
	}
	Ok(())
}
/// Leaves this process and its children no file that another command reads, now
/// or later: the guest is read-only, and what stays writable is an empty folder
/// in memory that goes with the last of them. Only `stage`, the folder of this
/// one call, is the same as outside.
pub fn private_files(root: &Path, stage: &Path) -> Result<()> {
	ensure!(
		stage.parent() == Some(Path::new("/tmp")),
		"invalid stage folder"
	);
	directory(stage)?;
	check(unsafe { libc::unshare(libc::CLONE_NEWNS) })?;
	let set =
		|source: &Path, target: &Path, kind: &std::ffi::CStr, flags, options: &std::ffi::CStr| {
			let source = CString::new(source.as_os_str().as_encoded_bytes())?;
			let at = CString::new(target.as_os_str().as_encoded_bytes())?;
			check(unsafe {
				libc::mount(
					source.as_ptr(),
					at.as_ptr(),
					kind.as_ptr(),
					flags,
					options.as_ptr().cast(),
				)
			})
			.with_context(|| format!("private mount {}", target.display()))
		};
	let none = Path::new("none");
	// Nothing mounted from here on is seen outside.
	set(
		none,
		Path::new("/"),
		c"",
		libc::MS_REC | libc::MS_PRIVATE,
		c"",
	)?;
	set(root, root, c"", libc::MS_BIND | libc::MS_REC, c"")?;
	let read_only = libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY;
	set(none, root, c"", read_only, c"")?;
	let dev = root.join("dev");
	set(&dev, &dev, c"", libc::MS_BIND | libc::MS_REC, c"")?;
	set(none, &dev, c"", read_only, c"")?;
	for empty in [
		"work",
		"scratch",
		"tmp",
		"dev/shm",
		"var/cache/aidash-packages",
		"var/lib/docker",
	] {
		let target = root.join(empty);
		if !target.try_exists()? {
			continue;
		}
		directory(&target)?;
		set(
			Path::new("tmpfs"),
			&target,
			c"tmpfs",
			libc::MS_NOSUID | libc::MS_NODEV,
			c"mode=0755,size=256m",
		)?;
	}
	let staged = root.join(stage.strip_prefix("/")?);
	mkdir(&staged)?;
	set(stage, &staged, c"", libc::MS_BIND, c"")
}
fn hash(v: &Value) -> Result<&str> {
	let s = v.as_str().context("missing digest")?;
	ensure!(
		s.len() == 64
			&& s.bytes()
				.all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
		"invalid digest"
	);
	Ok(s)
}
fn patch(state: &Path, work: &Path, spec: &Value) -> Result<()> {
	let id = uuid::Uuid::parse_str(spec["id"].as_str().context("missing patch id")?)?.to_string();
	let source = Path::new(CACHE).join(hash(&spec["digest"])?).join("work");
	let marker = state.join("applied-patch");
	if marker.try_exists()? && read(&marker)? == id.as_bytes() {
		return Ok(());
	}
	let paths: Value = serde_json::from_slice(&read(&source.join("paths.json"))?)?;
	let mut ops = paths
		.as_object()
		.context("invalid patch")?
		.iter()
		.collect::<Vec<_>>();
	ops.sort_by_key(|(p, v)| (!v.is_null(), std::cmp::Reverse(p.matches('/').count())));
	'apply: for (name, v) in ops {
		safe(Path::new(name))?;
		let mut p = work.to_owned();
		for part in name.split('/').take(name.matches('/').count()) {
			p.push(part);
			if v.is_null() && !p.try_exists()? {
				continue 'apply;
			}
			mkdir(&p)?;
		}
		let dest = work.join(name);
		if v.is_null() {
			remove(&dest)?
		} else {
			let mut tmp = tempfile::NamedTempFile::new_in(&p)?;
			io::copy(
				&mut regular(&source.join("files").join(hash(v)?))?,
				&mut tmp,
			)?;
			let mut mode = 0o644;
			if let Ok(m) = dest.symlink_metadata() {
				if m.is_file() {
					std::os::unix::fs::fchown(tmp.as_file(), Some(m.uid()), Some(m.gid()))?;
					mode = m.mode() & 0o777
				}
				if m.is_dir() {
					fs::remove_dir(&dest)?
				}
			}
			tmp.as_file()
				.set_permissions(fs::Permissions::from_mode(mode))?;
			tmp.as_file().sync_all()?;
			tmp.persist(dest)?;
		}
		File::open(p)?.sync_all()?;
	}
	atomic(&marker, 0o600, id.as_bytes())
}
fn seed(src: &Path, dst: &Path) -> Result<()> {
	if !src.try_exists()? {
		return Ok(());
	}
	directory(src)?;
	mkdir(dst)?;
	for entry in fs::read_dir(src)? {
		let e = entry?;
		let dest = dst.join(e.file_name());
		if e.file_type()?.is_dir() {
			seed(&e.path(), &dest)?
		} else {
			atomic(&dest, 0o644, regular(&e.path())?)?
		}
	}
	Ok(())
}
fn mask(src: &Path, dst: &Path) -> Result<()> {
	if !src.symlink_metadata().is_ok_and(|m| m.is_dir()) {
		return Ok(());
	}
	for entry in fs::read_dir(src)? {
		let e = entry?;
		let target = dst.join(e.file_name());
		match target.symlink_metadata() {
			Err(err) if err.kind() == io::ErrorKind::NotFound => special(&target, false)?,
			Err(err) => return Err(err.into()),
			Ok(m) if m.is_dir() => mask(&e.path(), &target)?,
			_ => (),
		}
	}
	Ok(())
}
fn inherited(state: &Path, base: &str, image: &Path, id: &str, v: &Value) -> Result<PathBuf> {
	let key = hash(&v["digest"])?;
	let parent = dirs(state, "inherited")?;
	let out = parent.join(format!("{key}-{base}-{:x}", Sha256::digest(id)));
	if out.try_exists()? {
		directory(&out)?;
		return Ok(out);
	}
	let source = Path::new(CACHE).join(key).join("work");
	let layout: std::collections::BTreeMap<String, Value> =
		serde_json::from_slice(&read(&source.join("layout.json"))?)?;
	let temp = tempfile::tempdir_in(&parent)?;
	let stage = temp.path();
	let mut folders = vec![];
	for (name, item) in &layout {
		let path = Path::new(name);
		safe(path)?;
		let mut seeded = false;
		for ancestor in path.ancestors().skip(1) {
			if let Some(a) = layout.get(ancestor.to_str().unwrap()) {
				ensure!(
					matches!(a["kind"].as_str(), Some("directory" | "opaque")),
					"non-directory ancestor"
				);
				seeded |= a["kind"] == "opaque" && ancestor.starts_with("work");
			}
		}
		if path.starts_with("work") && item["kind"] == "opaque" && !seeded {
			let dest = stage.join(path);
			fs::create_dir_all(dest.parent().unwrap())?;
			seed(&Path::new(CACHE).join(base).join(path), &dest)?;
		}
	}
	for (name, item) in &layout {
		let p = stage.join(name);
		let work = name.starts_with("work/");
		let current = Path::new(CACHE).join(base).join(name);
		if let Some((prefix, _)) = name.rsplit_once('/') {
			dirs(stage, prefix)?;
		}
		match item["kind"].as_str() {
			Some("directory" | "opaque") => {
				mkdir(&p)?;
				folders.push((name, p, item));
				continue;
			}
			Some("file") => {
				let blob = hash(&item["digest"])?;
				let content = if work {
					if !current.is_file() {
						continue;
					}
					current
				} else {
					source.join("files").join(blob)
				};
				remove(&p)?;
				if let Some(first) = item["hardlink"].as_str()
					&& layout
						.get(first)
						.is_some_and(|x| x["kind"] == "file" && x["digest"] == blob)
					&& stage.join(first).is_file()
					&& (!work || digest(&stage.join(first))? == digest(&content)?)
				{
					fs::hard_link(stage.join(first), &p)?
				} else {
					atomic(&p, 0o600, regular(&content)?)?
				}
			}
			Some("deleted") => {
				if !work || !current.try_exists()? {
					special(&p, false)?
				}
				continue;
			}
			Some("symlink") => symlink(item["symlink"].as_str().context("invalid symlink")?, &p)?,
			Some("fifo") => special(&p, true)?,
			_ => bail!("invalid inherited kind"),
		}
		metadata(&p, item, true)?;
	}
	for (name, p, item) in folders.into_iter().rev() {
		if item["kind"] == "opaque" {
			let mut src = image.to_owned();
			for part in name.split('/') {
				src.push(part);
				if !src.symlink_metadata().is_ok_and(|m| m.is_dir()) {
					break;
				}
			}
			if src == image.join(name) {
				mask(&src, &p)?
			}
		}
		metadata(&p, item, true)?;
	}
	fs::rename(stage, &out)?;
	Ok(out)
}
pub fn overlay(state: &Path, b: &Value) -> Result<()> {
	let base = hash(&b["base_manifest"])?;
	let id = env::var("AIDASH_IMAGE_ID")?;
	let mounts = fs::read_to_string("/proc/self/mountinfo")?;
	for path in [CACHE, "/task-image"] {
		ensure!(
			mounts.lines().any(|line| {
				let mut parts = line.split_whitespace();
				parts.nth(4) == Some(path)
					&& parts
						.next()
						.is_some_and(|v| v.split(',').any(|s| s == "ro"))
			}),
			"read-only mount required"
		)
	}
	let image = Path::new(
		if env::var("AIDASH_IMAGE_SOURCE").as_deref() == Ok("nodeCache") {
			"/task-image/rootfs"
		} else {
			"/task-image"
		},
	);
	directory(image)?;
	let root = dirs(state, "image-root/rootfs")?;
	let upper = dirs(state, "upper")?;
	let workdir = dirs(state, "overlay-work")?;
	let mut layers = image.display().to_string();
	if base != "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a" {
		directory(&Path::new(CACHE).join(base))?;
		layers = format!("{CACHE}/{base}:{layers}");
	}
	if !b["inherited"].is_null() {
		layers = format!(
			"{}:{layers}",
			inherited(state, base, image, &id, &b["inherited"])?.display()
		)
	}
	mount(
		"overlay",
		&root,
		Some(format!(
			"lowerdir={layers},upperdir={},workdir={}",
			upper.display(),
			workdir.display()
		)),
	)?;
	let work = dirs(&root, "work")?;
	if !b["patch"].is_null() {
		patch(state, &work, &b["patch"])?
	}
	mount(work.to_str().unwrap(), &dirs(state, "scratch")?, None)?;
	mount(
		"/task-packages/data",
		&dirs(&root, "var/cache/aidash-packages")?,
		None,
	)?;
	let cargo = dirs(&root, "var/lib/aidash-cargo")?;
	for part in ["registry", "git"] {
		if let Err(e) = symlink(
			format!("/var/cache/aidash-packages/cargo-{part}"),
			cargo.join(part),
		) && e.kind() != io::ErrorKind::AlreadyExists
		{
			return Err(e.into());
		}
	}
	let data = read(Path::new("/run/aidash-image/environment.json"))?;
	ensure!(
		data.len() <= 131072 && serde_json::from_slice::<Value>(&data)?.is_object(),
		"invalid image environment"
	);
	atomic(&state.join("image-root/environment.json"), 0o600, &data[..])?;
	atomic(
		&state.join("image-root/image-identity.json"),
		0o600,
		json!({"image":id}).to_string().as_bytes(),
	)
}

// A non-Task root is copied once from the pinned image, on the destination
// volume. A reset publishes a complete replacement without touching scratch.
pub fn initialize(state: &Path) -> Result<()> {
	let store = dirs(state, "image-root")?;
	let root = store.join("rootfs");
	let backup = store.join("rootfs.previous");
	for path in [&root, &backup] {
		match path.symlink_metadata() {
			Ok(m) => ensure!(m.is_dir(), "invalid system root"),
			Err(e) if e.kind() == io::ErrorKind::NotFound => (),
			Err(e) => return Err(e.into()),
		}
	}
	if !root.try_exists()? && backup.try_exists()? {
		fs::rename(&backup, &root)?
	}
	let reset = env::var("AIDASH_RESET_REQUEST")
		.ok()
		.filter(|s| !s.is_empty());
	let marker = store.join("image-identity.json");
	if root.try_exists()?
		&& (reset.is_none()
			|| marker.try_exists()?
				&& serde_json::from_slice::<Value>(&read(&marker)?)?["reset_request"]
					== json!(reset))
	{
		return Ok(());
	}
	let image = if env::var("AIDASH_IMAGE_SOURCE").as_deref() == Ok("nodeCache") {
		Path::new("/task-image/rootfs")
	} else {
		Path::new("/task-image")
	};
	directory(image)?;
	let mut identity = json!({"image":env::var("AIDASH_IMAGE_ID")?});
	if let Some(id) = reset {
		identity["reset_request"] = json!(id)
	}
	let stage = tempfile::tempdir_in(&store)?;
	copy_image(
		image,
		stage.path(),
		true,
		&mut std::collections::HashMap::new(),
	)?;
	remove(&marker)?;
	File::open(&store)?.sync_all()?;
	checkpoint::publish_tree(stage, &store, "rootfs")?;
	let data = read(Path::new("/run/aidash-image/environment.json"))?;
	ensure!(
		data.len() <= 131072 && serde_json::from_slice::<Value>(&data)?.is_object(),
		"invalid image environment"
	);
	atomic(&store.join("environment.json"), 0o600, &data[..])?;
	atomic(&marker, 0o600, identity.to_string().as_bytes())
}
fn copy_image(
	src: &Path,
	dst: &Path,
	top: bool,
	links: &mut std::collections::HashMap<(u64, u64), PathBuf>,
) -> Result<()> {
	let m = src.symlink_metadata()?;
	if m.is_dir() {
		mkdir(dst)?;
		for e in fs::read_dir(src)? {
			let e = e?;
			if top
				&& matches!(
					e.file_name().to_str(),
					Some(
						"scratch"
							| "work" | "scratch-system"
							| "scratch-image" | "proc"
							| "sys" | "dev" | "tmp"
							| ".aidash-helpers"
					)
				) {
				continue;
			}
			copy_image(&e.path(), &dst.join(e.file_name()), false, links)?;
		}
	} else if m.is_symlink() {
		symlink(fs::read_link(src)?, dst)?
	} else if m.is_file() {
		if m.nlink() > 1
			&& let Some(previous) = links.insert((m.dev(), m.ino()), dst.to_owned())
		{
			fs::hard_link(previous, dst)?;
			return Ok(());
		}
		fs::copy(src, dst)?;
	} else {
		bail!("unsupported image file")
	}
	std::os::unix::fs::lchown(dst, Some(m.uid()), Some(m.gid()))?;
	if !m.is_symlink() {
		fs::set_permissions(dst, m.permissions())?;
		for attr in xattr::list(src)? {
			if let Some(value) = xattr::get(src, &attr)? {
				xattr::set(dst, &attr, &value)?
			}
		}
	}
	filetime::set_symlink_file_times(
		dst,
		filetime::FileTime::from_last_access_time(&m),
		filetime::FileTime::from_last_modification_time(&m),
	)?;
	Ok(())
}
