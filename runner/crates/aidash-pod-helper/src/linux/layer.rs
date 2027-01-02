use super::*;
use crate::checkpoint::{digest, metadata, safe, special};
use sha2::{Digest, Sha256};
use std::{ffi::CString, os::unix::fs::symlink};
/// The files of each recorded version, by its digest.
const CACHE: &str = "/space-base";
/// The image a root was made of, by its path on the volume. A start of a Task Layer
/// writes it last, before any command runs.
const IDENTITY: &str = "image-root/image-identity.json";
/// What an inherited lower records of each member, by its path in the root.
type Layout = std::collections::BTreeMap<String, Value>;

fn is_dir(p: &Path) -> bool {
	p.symlink_metadata().is_ok_and(|m| m.is_dir())
}
/// Whether there is anything at `p`. Nothing is below a file.
fn present(p: &Path) -> Result<bool> {
	match p.symlink_metadata() {
		Err(e)
			if matches!(
				e.kind(),
				io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
			) =>
		{
			Ok(false)
		}
		m => Ok(m.map(|_| true)?),
	}
}
fn clear(p: &Path) -> Result<()> {
	if is_dir(p) {
		Ok(fs::remove_dir_all(p)?)
	} else {
		remove(p)
	}
}
fn layout(cache: &Path, inherited: &Value) -> Result<Layout> {
	if inherited.is_null() {
		return Ok(Layout::new());
	}
	let source = cache.join(hash(&inherited["digest"])?).join("work");
	Ok(serde_json::from_slice(&read(&source.join("layout.json"))?)?)
}
/// The content a patch gives each path under `work`, or null where it deletes a file.
fn changes(cache: &Path, spec: &Value) -> Result<serde_json::Map<String, Value>> {
	if spec.is_null() {
		return Ok(serde_json::Map::new());
	}
	let source = cache.join(hash(&spec["digest"])?).join("work");
	Ok(serde_json::from_slice(&read(&source.join("paths.json"))?)?)
}
/// Whether no command ran on the volume yet.
fn fresh(state: &Path) -> Result<bool> {
	Ok(!state.join(IDENTITY).try_exists()?)
}
/// Whether the copy behind `layout` had nothing where its base has the folder `p`.
fn absent(layout: &Layout, p: &Path) -> bool {
	let kind = |p: &Path| layout.get(p.to_str()?)?["kind"].as_str();
	match kind(p) {
		Some(own) => own == "deleted",
		None => p
			.ancestors()
			.skip(1)
			.find_map(kind)
			.is_some_and(|above| matches!(above, "deleted" | "opaque")),
	}
}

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
	let proxy_enabled = env::var("AIDASH_PROXY_ENABLED").as_deref() == Ok("true")
		|| env::var_os("HTTPS_PROXY").is_some();
	crate::package_env::configure_root(root, proxy_enabled)?;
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
	if Path::new("/opt/aidash-acp").try_exists()? {
		let tools = dirs(root, ".aidash-acp")?;
		mount("/opt/aidash-acp", &tools, None)?;
		read_only(&tools)?;
		// Anchor the guest targets before it can replace directories with links.
		for dir in ["var/lib/aidash-acp", "tmp/aidash-acp", "context"] {
			let dest = dirs(root, dir)?;
			mount(&format!("/{dir}"), &dest, None)?;
			read_only(&dest)?;
		}
		mount("/scratch-system/scratch", Path::new("/work"), None)?;
	} else if Path::new("/context").try_exists()? {
		// In a 2-container delegated_auth Pod, expose shared `/context` read-only
		// inside the guest rootfs at the same absolute path so forwarded Plugin
		// stdio MCP servers and command hooks can read it (ADR 0298).
		let dest = dirs(root, "context")?;
		mount("/context", &dest, None)?;
		read_only(&dest)?;
	}
	Ok(())
}
fn set(
	source: &Path,
	target: &Path,
	kind: &std::ffi::CStr,
	flags: libc::c_ulong,
	options: &std::ffi::CStr,
) -> Result<()> {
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
}

fn private_mounts() -> Result<()> {
	check(unsafe { libc::unshare(libc::CLONE_NEWNS) })?;
	set(
		Path::new("none"),
		Path::new("/"),
		c"",
		libc::MS_REC | libc::MS_PRIVATE,
		c"",
	)
}

/// Only the harness's HOME, session, bridge and read-only Shared Task Context
/// cross the chroot. Each turn gets fresh mounts, even when another operation
/// is still using the Pod.
pub(crate) fn acp_turn() -> Result<()> {
	private_mounts()?;
	for (dir, mode, ro) in [
		("var/lib/aidash-acp", c"mode=0700", false),
		("tmp/aidash-acp", c"mode=0700", true),
		("context", c"mode=0755", true),
	] {
		let trusted = Path::new("/").join(dir);
		let guest = Path::new(ROOT).join(dir);
		directory(&guest)?;
		set(
			Path::new("tmpfs"),
			&trusted,
			c"tmpfs",
			libc::MS_NOSUID | libc::MS_NODEV,
			mode,
		)?;
		mount(trusted.to_str().unwrap(), &guest, None)?;
		if ro {
			read_only(&guest)?;
		}
	}
	Ok(())
}

fn read_only(target: &Path) -> Result<()> {
	set(
		Path::new("none"),
		target,
		c"",
		libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV,
		c"",
	)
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
	private_mounts()?;
	let none = Path::new("none");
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
/// Writes the changes of `spec` over `work`. Until a command ran on the volume, a
/// file comes back as the copy behind `inherited` had it, with its metadata and the
/// links between its names, and a folder that the copy did not show goes with its
/// files: a Layer that resumes its saved copy inherits the layout of that copy, and
/// its own files come in the patch. Later all that is there is the Task's, and a
/// patch changes only the contents of files.
fn patch(cache: &Path, state: &Path, work: &Path, spec: &Value, inherited: &Value) -> Result<()> {
	let id = uuid::Uuid::parse_str(spec["id"].as_str().context("missing patch id")?)?.to_string();
	let source = cache.join(hash(&spec["digest"])?).join("work");
	let marker = state.join("applied-patch");
	if marker.try_exists()? && read(&marker)? == id.as_bytes() {
		return Ok(());
	}
	let fresh = fresh(state)?;
	let layout = if fresh {
		layout(cache, inherited)?
	} else {
		Layout::new()
	};
	let changes = changes(cache, spec)?;
	let mut ops = changes.iter().collect::<Vec<_>>();
	ops.sort_by_key(|(p, v)| (!v.is_null(), std::cmp::Reverse(p.matches('/').count())));
	// Folders above deleted files, each after the one that holds it.
	let mut folders = std::collections::BTreeSet::new();
	// The first path written of each file, by the name the copy listed it under
	// first. That name can have other content since.
	let mut written = std::collections::HashMap::new();
	'apply: for (name, v) in ops {
		safe(Path::new(name))?;
		if v.is_null() {
			folders.extend(Path::new(name).ancestors().skip(1))
		}
		let mut p = work.to_owned();
		for part in name.split('/').take(name.matches('/').count()) {
			p.push(part);
			if v.is_null() && !is_dir(&p) {
				continue 'apply;
			}
			mkdir(&p)?;
		}
		let dest = work.join(name);
		let is_file = dest.symlink_metadata().is_ok_and(|m| m.is_file());
		if v.is_null() {
			// The patch deletes a file. Another member in its place stays.
			if is_file {
				remove(&dest)?
			}
		} else {
			let content = hash(v)?;
			if !fresh && is_file && digest(&dest)? == content {
				continue;
			}
			let saved = layout
				.get_key_value(&format!("work/{name}"))
				.filter(|(_, item)| item["kind"] == "file");
			let file = saved
				.filter(|(_, item)| item["digest"] == content)
				.map(|(name, item)| (item["hardlink"].as_str().unwrap_or(name), content));
			if let Some(first) = file.and_then(|file| written.get(&file)) {
				clear(&dest)?;
				fs::hard_link(first, &dest)?
			} else {
				place(&source, content, &dest, saved.map(|(_, item)| item))?;
				written.extend(file.map(|file| (file, dest)))
			}
		}
		File::open(p)?.sync_all()?;
	}
	for folder in folders.into_iter().rev() {
		let p = work.join(folder);
		if absent(&layout, &Path::new("work").join(folder))
			&& is_dir(&p)
			&& fs::read_dir(&p)?.next().is_none()
		{
			fs::remove_dir(&p)?;
			File::open(p.parent().unwrap())?.sync_all()?
		}
	}
	atomic(&marker, 0o600, id.as_bytes())
}
/// Puts the file `content` of the patch `source` at `dest`, with the metadata
/// `saved` records or else the owner and mode of the file it replaces.
fn place(source: &Path, content: &str, dest: &Path, saved: Option<&Value>) -> Result<()> {
	let mut tmp = tempfile::NamedTempFile::new_in(dest.parent().context("missing parent")?)?;
	io::copy(&mut regular(&source.join("files").join(content))?, &mut tmp)?;
	if let Some(item) = saved {
		metadata(tmp.path(), item, true)?;
		if item["digest"] != content {
			filetime::set_file_mtime(tmp.path(), filetime::FileTime::now())?
		}
	} else {
		let mut mode = 0o644;
		if let Ok(m) = dest.symlink_metadata()
			&& m.is_file()
		{
			std::os::unix::fs::fchown(tmp.as_file(), Some(m.uid()), Some(m.gid()))?;
			mode = m.mode() & 0o777
		}
		tmp.as_file()
			.set_permissions(fs::Permissions::from_mode(mode))?
	}
	tmp.as_file().sync_all()?;
	if is_dir(dest) {
		fs::remove_dir_all(dest)?
	}
	tmp.persist(dest)?;
	Ok(())
}
/// Copies the files of `src` to `dst`, but none that `own` names by its path in `src`.
fn seed(src: &Path, dst: &Path, own: &dyn Fn(&Path) -> bool) -> Result<()> {
	if !is_dir(src) {
		return Ok(());
	}
	directory(src)?;
	mkdir(dst)?;
	for entry in fs::read_dir(src)? {
		let e = entry?;
		let dest = dst.join(e.file_name());
		if e.file_type()?.is_dir() {
			seed(&e.path(), &dest, own)?
		} else if !own(&e.path()) {
			atomic(&dest, 0o644, regular(&e.path())?)?
		}
	}
	Ok(())
}
fn mask(src: &Path, dst: &Path) -> Result<()> {
	if !is_dir(src) {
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
/// The folder of `state` that shows what `v` recorded over the base. The base
/// holds the work files of a new Layer already. One that resumes its saved copy
/// can have another member where the base has a file, or a file below it. What the
/// first `patch` writes is left out: it would take the room of each file twice.
fn inherited(
	cache: &Path,
	state: &Path,
	base: &str,
	image: &Path,
	id: &str,
	v: &Value,
	patch: &Value,
) -> Result<PathBuf> {
	let key = hash(&v["digest"])?;
	let parent = dirs(state, "inherited")?;
	let out = parent.join(format!("{key}-{base}-{:x}", Sha256::digest(id)));
	if out.try_exists()? {
		directory(&out)?;
		return Ok(out);
	}
	let source = cache.join(key).join("work");
	let layout = layout(cache, v)?;
	let base = cache.join(base);
	let mut own = serde_json::Map::new();
	if fresh(state)? {
		own = changes(cache, patch)?
	}
	let own = |p: &Path| {
		p.strip_prefix(base.join("work"))
			.is_ok_and(|p| own.get(p.to_str().unwrap()).is_some_and(|v| !v.is_null()))
	};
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
			seed(&base.join(path), &dest, &own)?;
		}
	}
	for (name, item) in &layout {
		let p = stage.join(name);
		let work = name.starts_with("work/");
		let current = base.join(name);
		if let Some((prefix, _)) = name.rsplit_once('/') {
			dirs(stage, prefix)?;
		}
		match item["kind"].as_str() {
			Some("directory" | "opaque") => {
				if !is_dir(&p) {
					remove(&p)?
				}
				mkdir(&p)?;
				folders.push((name, p, item));
				continue;
			}
			Some("file") => {
				let blob = hash(&item["digest"])?;
				let content = if work {
					if !current.is_file() || own(&current) {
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
				if !work || !present(&current)? {
					special(&p, false)?
				}
				continue;
			}
			Some("symlink") => {
				clear(&p)?;
				symlink(item["symlink"].as_str().context("invalid symlink")?, &p)?
			}
			Some("fifo") => {
				clear(&p)?;
				special(&p, true)?
			}
			_ => bail!("invalid inherited kind"),
		}
		metadata(&p, item, true)?;
	}
	for (name, p, item) in folders.into_iter().rev() {
		if item["kind"] == "opaque" {
			let mut src = image.to_owned();
			for part in name.split('/') {
				src.push(part);
				if !is_dir(&src) {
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
	let cache = Path::new(CACHE);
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
	// Keep the Task Layer's checkpoint path and expose the same upper to
	// the supervisor's image usage meter, outside the guest root.
	mount(
		upper.to_str().unwrap(),
		&dirs(state, "image-root/upper")?,
		None,
	)?;
	let workdir = dirs(state, "overlay-work")?;
	let mut layers = image.display().to_string();
	if base != "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a" {
		directory(&cache.join(base))?;
		layers = format!("{CACHE}/{base}:{layers}");
	}
	if !b["inherited"].is_null() {
		layers = format!(
			"{}:{layers}",
			inherited(cache, state, base, image, &id, &b["inherited"], &b["patch"])?.display()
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
		patch(cache, state, &work, &b["patch"], &b["inherited"])?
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
		&state.join(IDENTITY),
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

#[cfg(test)]
mod tests {
	use super::*;
	use std::os::unix::fs::FileTypeExt;

	struct Rig {
		temp: tempfile::TempDir,
	}
	impl Rig {
		fn new() -> Self {
			let temp = tempfile::tempdir().unwrap();
			for part in ["cache", "state", "image", "work"] {
				fs::create_dir(temp.path().join(part)).unwrap()
			}
			Self { temp }
		}
		fn at(&self, part: &str) -> PathBuf {
			self.temp.path().canonicalize().unwrap().join(part)
		}
		/// Caches a version with `files` and returns its digest.
		fn version(&self, files: &[(&str, &str)]) -> String {
			let digest = sum(&format!("{files:?}"));
			write(&self.at("cache").join(&digest).join("work"), files);
			digest
		}
		/// Caches the layout of a copy, as a placement names it.
		fn layout(&self, members: &Value) -> Value {
			json!({"digest": self.version(&[("layout.json", &members.to_string())])})
		}
		/// Caches a patch that gives each path its content, or deletes it.
		fn changes(&self, id: u128, changes: &[(&str, Option<&str>)]) -> Value {
			let mut paths = json!({});
			let mut files = vec![];
			for (name, content) in changes {
				paths[*name] = json!(content.map(sum));
				files.extend(content.map(|content| (format!("files/{}", sum(content)), content)));
			}
			let paths = paths.to_string();
			let mut version = vec![("paths.json", paths.as_str())];
			version.extend(
				files
					.iter()
					.map(|(name, content)| (name.as_str(), *content)),
			);
			json!({"id": uuid::Uuid::from_u128(id), "digest": self.version(&version)})
		}
		fn apply(&self, spec: &Value, inherited: &Value) {
			let [cache, state, work] = ["cache", "state", "work"].map(|part| self.at(part));
			patch(&cache, &state, &work, spec, inherited).unwrap()
		}
		/// The Pod started, so its Task may have run commands since.
		fn started(&self) {
			write(
				&self.at("state"),
				&[("image-root/image-identity.json", "{}")],
			)
		}
		/// The content, mode and `user.note` of a work file, and whether it has
		/// the time its copy recorded.
		fn shown(&self, name: &str) -> (String, u32, Option<String>, bool) {
			let p = self.at("work").join(name);
			let m = p.symlink_metadata().unwrap();
			let note = xattr::get(&p, "user.note").unwrap();
			(
				fs::read_to_string(&p).unwrap(),
				m.mode() & 0o7777,
				note.map(|note| String::from_utf8(note).unwrap()),
				(m.mtime(), m.mtime_nsec()) == (1_700_000_000, 250_000_000),
			)
		}
	}
	fn sum(content: &str) -> String {
		format!("{:x}", Sha256::digest(content))
	}
	fn write(root: &Path, files: &[(&str, &str)]) {
		for (name, content) in files {
			let p = root.join(name);
			fs::create_dir_all(p.parent().unwrap()).unwrap();
			fs::write(p, content).unwrap()
		}
	}
	/// A member as the layout of a copy records it.
	fn member(kind: &str, mode: u32, more: Value) -> Value {
		let mut item = json!({
			"kind": kind, "mode": mode, "mtime": 1_700_000_000.25, "xattrs": {},
			"uid": unsafe { libc::geteuid() }, "gid": unsafe { libc::getegid() },
		});
		item.as_object_mut()
			.unwrap()
			.extend(more.as_object().unwrap().clone());
		item
	}

	#[test]
	fn an_inherited_lower_shows_the_members_that_replaced_base_files() {
		let rig = Rig::new();
		let base = rig.version(&[
			("file", "a folder now"),
			("folder/a", "a link now"),
			("made/node", "a folder now"),
			("made/link", "a link now"),
			("made/kept", "kept"),
		]);
		let layout = json!({
			"work/file": member("opaque", 0o755, json!({})),
			"work/file/gone": {"kind": "deleted"},
			"work/file/pipe": member("fifo", 0o600, json!({})),
			"work/folder": member("symlink", 0o777, json!({"symlink": "made"})),
			"work/made": member("opaque", 0o755, json!({})),
			"work/made/link": member("symlink", 0o777, json!({"symlink": "node"})),
			"work/made/node": member("directory", 0o700, json!({})),
		});
		let digest = rig.version(&[("layout.json", &layout.to_string())]);

		let lower = inherited(
			&rig.at("cache"),
			&rig.at("state"),
			&base,
			&rig.at("image"),
			"image",
			&json!({ "digest": digest }),
			&Value::Null,
		)
		.unwrap()
		.join("work");

		let kind = |name: &str| lower.join(name).symlink_metadata().unwrap().file_type();
		assert!(kind("file").is_dir());
		assert!(kind("file/gone").is_char_device());
		assert!(kind("file/pipe").is_fifo());
		assert_eq!(
			fs::read_link(lower.join("folder")).unwrap(),
			Path::new("made")
		);
		assert_eq!(
			fs::read_link(lower.join("made/link")).unwrap(),
			Path::new("node")
		);
		assert!(kind("made/node").is_dir());
		assert_eq!(fs::read(lower.join("made/kept")).unwrap(), b"kept");
	}

	#[test]
	fn an_inherited_lower_has_no_copy_of_what_the_first_patch_writes() {
		let rig = Rig::new();
		let base = rig.version(&[
			("mine", "before"),
			("theirs", "theirs"),
			("made/mine", "before"),
			("made/gone", "gone"),
		]);
		let file = |content| member("file", 0o755, json!({"digest": sum(content)}));
		let layout = rig.layout(&json!({
			"work/mine": file("after"),
			"work/theirs": file("theirs"),
			"work/made": member("opaque", 0o755, json!({})),
			"work/made/mine": file("after"),
		}));
		let after = Some("after");
		let changes = [("mine", after), ("made/mine", after), ("made/gone", None)];
		let spec = rig.changes(1, &changes);
		let lower = |state: &str| {
			let state = rig.at(state);
			fs::create_dir_all(&state).unwrap();
			let (cache, image) = (rig.at("cache"), rig.at("image"));
			let lower = inherited(&cache, &state, &base, &image, "image", &layout, &spec);
			let work = lower.unwrap().join("work");
			["mine", "theirs", "made/mine", "made/gone"].map(|name| work.join(name).exists())
		};

		assert_eq!(lower("state"), [false, true, false, true]);
		// Later the volume itself decides which of them show.
		write(
			&rig.at("later"),
			&[("image-root/image-identity.json", "{}")],
		);
		assert_eq!(lower("later"), [true; 4]);
	}

	#[test]
	fn a_patch_gives_a_layer_the_files_of_its_copy_back() {
		let rig = Rig::new();
		let work = rig.at("work");
		// What the lowers show, or an earlier try left.
		write(
			&work,
			&[
				("folder/deep/a", "a file now"),
				("changed", "before"),
				("same", "same"),
				("theirs", "before"),
				("file/mine", "in a folder that was a file"),
			],
		);
		fs::set_permissions(work.join("theirs"), fs::Permissions::from_mode(0o600)).unwrap();
		let file = |mode, content| {
			let note = json!({"user.note": "bWluZQ=="});
			member(
				"file",
				mode,
				json!({"digest": sum(content), "xattrs": note}),
			)
		};
		let inherited = rig.layout(&json!({
			"work/run.sh": file(0o755, "script"),
			"work/merged": file(0o755, "mine alone"),
			"work/changed": file(0o1750, "after"),
			"work/same": file(0o600, "same"),
		}));
		let spec = rig.changes(
			1,
			&[
				("run.sh", Some("script")),
				("merged", Some("merged")),
				("changed", Some("after")),
				("changed/below", None),
				("same", Some("same")),
				("theirs", Some("after")),
				("new/file", Some("new")),
				("folder", Some("a file")),
				("folder/deep/a", None),
				("folder/deep/unknown", None),
				("file", None),
			],
		);

		rig.apply(&spec, &inherited);

		let mine = |content: &str, mode, kept| (content.into(), mode, Some("mine".into()), kept);
		let plain = |content: &str, mode| (content.into(), mode, None, false);
		assert_eq!(rig.shown("run.sh"), mine("script", 0o755, true));
		assert_eq!(rig.shown("changed"), mine("after", 0o1750, true));
		assert_eq!(rig.shown("same"), mine("same", 0o600, true));
		// A file that another Task's result changed is a new one.
		assert_eq!(rig.shown("merged"), mine("merged", 0o755, false));
		assert_eq!(rig.shown("theirs"), plain("after", 0o600));
		assert_eq!(rig.shown("new/file"), plain("new", 0o644));
		assert_eq!(rig.shown("folder"), plain("a file", 0o644));
		assert_eq!(rig.shown("file/mine").0, "in a folder that was a file");

		// The Pod starts again on the same volume: what the Task wrote stays.
		rig.started();
		fs::write(work.join("run.sh"), "edited").unwrap();
		rig.apply(&spec, &inherited);
		assert_eq!(rig.shown("run.sh"), mine("edited", 0o755, false));
	}

	#[test]
	fn a_patch_links_the_names_that_the_copy_had_for_one_file() {
		let rig = Rig::new();
		let work = rig.at("work");
		write(&work, &[("a", "before"), ("deep/c", "before")]);
		let file = |content, first: Option<&str>| {
			let first = first.map(|first| format!("work/{first}"));
			member(
				"file",
				0o640,
				json!({"digest": sum(content), "hardlink": first}),
			)
		};
		let inherited = rig.layout(&json!({
			"work/a": file("one", None),
			"work/b": file("one", Some("a")),
			"work/deep/c": file("one", Some("a")),
			"work/merged": file("one", Some("a")),
			"work/merged-too": file("one", Some("a")),
			"work/twin": file("one", None),
			// The copy lists these under a name that has another file since.
			"work/x": file("new", None),
			"work/y": file("old", Some("x")),
			"work/z": file("old", Some("x")),
		}));
		let spec = rig.changes(
			1,
			&[
				("a", Some("one")),
				("b", Some("one")),
				("deep/c", Some("one")),
				("merged", Some("another")),
				("merged-too", Some("another")),
				("twin", Some("one")),
				("x", Some("new")),
				("y", Some("old")),
				("z", Some("old")),
			],
		);
		let inode = |name: &str| work.join(name).metadata().unwrap().ino();

		// The first try ended before its marker was written.
		for _ in 0..2 {
			rig.apply(&spec, &inherited);
			fs::remove_file(rig.at("state/applied-patch")).unwrap();

			assert_eq!(rig.shown("a"), ("one".into(), 0o640, None, true));
			assert_eq!([inode("b"), inode("deep/c")], [inode("a"); 2]);
			assert_eq!(work.join("a").metadata().unwrap().nlink(), 3);
			assert_ne!(inode("twin"), inode("a"), "the copy had two files");
			assert_eq!(inode("z"), inode("y"));
			assert_eq!([rig.shown("x").0, rig.shown("y").0], ["new", "old"]);
			// Another Task's result has a file for each name.
			assert_eq!(rig.shown("merged"), ("another".into(), 0o640, None, false));
			assert_ne!(inode("merged-too"), inode("merged"));
		}
		fs::write(work.join("b"), "through b").unwrap();
		assert_eq!(rig.shown("deep/c").0, "through b");
		assert_eq!(rig.shown("twin").0, "one");
	}

	#[test]
	fn a_folder_that_the_copy_did_not_show_goes_with_its_files() {
		let rig = Rig::new();
		let work = rig.at("work");
		// The base shows through the volume.
		write(
			&work,
			&[
				("gone/deep/a", "a"),
				("gone/b", "b"),
				("emptied/a", "a"),
				("remade/old/a", "a"),
				("remade/new", "new"),
				("shared/a", "a"),
				("shared/theirs", "from another Task since"),
			],
		);
		let inherited = rig.layout(&json!({
			"work/gone": {"kind": "deleted"},
			"work/emptied": member("directory", 0o755, json!({})),
			"work/emptied/a": {"kind": "deleted"},
			"work/remade": member("opaque", 0o755, json!({})),
			"work/remade/new": member("file", 0o644, json!({"digest": sum("new")})),
			"work/shared": {"kind": "deleted"},
		}));
		let deleted = [
			("gone/deep/a", None),
			("gone/b", None),
			("emptied/a", None),
			("remade/old/a", None),
			("shared/a", None),
		];

		rig.apply(&rig.changes(1, &deleted), &inherited);

		let there = |name: &str| work.join(name).symlink_metadata().is_ok();
		assert!(!there("gone") && !there("remade/old"));
		assert!(there("emptied") && !there("emptied/a"));
		assert!(there("remade/new"));
		assert!(there("shared/theirs") && !there("shared/a"));

		// From then on a folder is the Task's.
		rig.started();
		fs::create_dir(work.join("gone")).unwrap();
		rig.apply(&rig.changes(2, &deleted), &inherited);
		assert!(there("gone"));
	}

	#[test]
	fn a_later_patch_leaves_a_file_that_has_its_content() {
		let rig = Rig::new();
		let work = rig.at("work");
		let file = |first: Option<&str>| {
			let note = json!({"user.note": "bWluZQ=="});
			let first = first.map(|first| format!("work/{first}"));
			let more = json!({"digest": sum("one"), "hardlink": first, "xattrs": note});
			member("file", 0o755, more)
		};
		let inherited = rig.layout(&json!({
			"work/a": file(None),
			"work/b": file(Some("a")),
			"work/changed": file(None),
		}));
		let one = Some("one");
		rig.apply(
			&rig.changes(1, &[("a", one), ("b", one), ("changed", one)]),
			&inherited,
		);
		rig.started();

		rig.apply(
			&rig.changes(2, &[("a", one), ("b", one), ("changed", Some("two"))]),
			&inherited,
		);

		let mine = |content: &str| (content.into(), 0o755, Some("mine".into()), true);
		assert_eq!([rig.shown("a"), rig.shown("b")], [mine("one"), mine("one")]);
		assert_eq!(work.join("a").metadata().unwrap().nlink(), 2);
		assert_eq!(rig.shown("changed"), ("two".into(), 0o755, None, false));
	}
}
