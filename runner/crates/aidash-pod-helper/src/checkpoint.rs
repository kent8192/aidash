use super::*;
use aidash_runner_protocol::task::{CheckpointObservation, LayerChunk, LayerManifest};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use sha2::{Digest, Sha256};
use std::{
	collections::{BTreeMap, HashMap},
	io::{Seek, SeekFrom},
	os::unix::fs::FileTypeExt,
};
use tar::{Builder, EntryType, Header};
use xattr::FileExt;

pub fn lease(volume: &Path, exclusive: bool) -> Result<OwnedFd> {
	directory(volume)?;
	let file = open(volume)?;
	ensure!(file.metadata()?.is_dir(), "not a volume");
	check(unsafe {
		libc::flock(
			file.as_raw_fd(),
			libc::LOCK_NB
				| if exclusive {
					libc::LOCK_EX
				} else {
					libc::LOCK_SH
				},
		)
	})?;
	Ok(file.into())
}
fn ctime(m: &fs::Metadata) -> i64 {
	m.ctime() * 1_000_000_000 + m.ctime_nsec()
}
fn format_pax_mtime(sec: i64, nsec: i64) -> String {
	let total = i128::from(sec) * 1_000_000_000 + i128::from(nsec);
	let sign = if total < 0 { "-" } else { "" };
	let abs = total.unsigned_abs();
	format!("{sign}{}.{:09}", abs / 1_000_000_000, abs % 1_000_000_000)
}
fn version(m: &fs::Metadata) -> (u64, u64, i64, u64) {
	(m.dev(), m.ino(), ctime(m), m.len())
}
pub fn digest(p: &Path) -> Result<String> {
	let mut hash = Sha256::new();
	io::copy(&mut regular(p)?, &mut hash)?;
	Ok(format!("{:x}", hash.finalize()))
}

#[derive(Default)]
struct Walk {
	versions: BTreeMap<PathBuf, (u64, u64, i64, u64)>,
	links: HashMap<(u64, u64), (String, u64)>,
}
struct Count<W>(W, u64);
impl<W: Write> Write for Count<W> {
	fn write(&mut self, b: &[u8]) -> io::Result<usize> {
		let n = self.0.write(b)?;
		self.1 += n as u64;
		Ok(n)
	}
	fn flush(&mut self) -> io::Result<()> {
		self.0.flush()
	}
}

impl Walk {
	fn visit<W: Write>(
		&mut self,
		p: &Path,
		name: &Path,
		tar: &mut Builder<Count<W>>,
		verify: bool,
	) -> Result<()> {
		let m = p.symlink_metadata()?;
		let v = version(&m);
		if verify {
			ensure!(self.versions.get(name) == Some(&v), "layer changed")
		} else {
			self.versions.insert(name.into(), v);
		}
		let mut f = if m.is_file() || m.is_dir() {
			let file = open(p)?;
			ensure!(version(&file.metadata()?) == v, "layer replaced");
			Some(file)
		} else {
			None
		};
		if !verify {
			let mut h = Header::new_gnu();
			h.set_metadata(&m);
			h.set_mode(m.mode() & 0o7777);
			h.set_size(0);
			ensure!(
				!(m.file_type().is_char_device() || m.file_type().is_block_device())
					|| m.rdev() == 0,
				"unsupported device"
			);
			let path = name.to_str().context("invalid layer path")?;
			let mut attrs = BTreeMap::from([
				("path".to_string(), path.to_string()),
				("AIDASH.ctime_ns".into(), ctime(&m).to_string()),
				("mtime".into(), format_pax_mtime(m.mtime(), m.mtime_nsec())),
			]);
			let mut body = false;
			if m.is_file() {
				if let Some((first, pos)) = self.links.get(&(m.dev(), m.ino())) {
					h.set_entry_type(EntryType::Link);
					attrs.insert("linkpath".into(), first.clone());
					attrs.insert("AIDASH.file_offset".into(), pos.to_string());
					attrs.insert("AIDASH.file_size".into(), m.len().to_string());
				} else {
					body = true;
					h.set_size(m.len())
				}
			} else if m.is_symlink() {
				attrs.insert(
					"linkpath".into(),
					fs::read_link(p)?
						.into_os_string()
						.into_string()
						.map_err(|_| anyhow::anyhow!("invalid link"))?,
				);
			} else if m.file_type().is_socket() {
				return Ok(());
			}
			if let Some(file) = &f
				&& (body || m.is_dir())
			{
				for key in file.list_xattr()? {
					let value = file.get_xattr(&key)?.context("attribute removed")?;
					attrs.insert(
						format!(
							"AIDASH.xattr.{}",
							key.to_str().context("invalid attribute")?
						),
						B64.encode(value),
					);
				}
			}
			tar.append_pax_extensions(attrs.iter().map(|(k, v)| (k.as_str(), v.as_bytes())))?;
			h.set_path(".")?;
			h.set_cksum();
			if body {
				if m.nlink() > 1 {
					self.links
						.insert((m.dev(), m.ino()), (path.into(), tar.get_ref().1 + 512));
				}
				tar.append(&h, f.as_mut().unwrap().take(m.len()))?;
			} else {
				tar.append(&h, io::empty())?;
			}
		}
		if m.is_dir() {
			// Pin ancestors while a live guest may rename entries.
			#[cfg(target_os = "linux")]
			let base = PathBuf::from(format!("/proc/self/fd/{}", f.as_ref().unwrap().as_raw_fd()));
			#[cfg(not(target_os = "linux"))]
			let base = p.to_owned();
			let mut names = fs::read_dir(&base)?
				.map(|e| e.map(|e| e.file_name()))
				.collect::<io::Result<Vec<_>>>()?;
			names.sort();
			for child in names {
				self.visit(&base.join(&child), &name.join(child), tar, verify)?;
			}
		}
		ensure!(
			version(&p.symlink_metadata()?) == v,
			"layer changed during snapshot"
		);
		Ok(())
	}
}
fn empty(volume: &Path) -> Result<()> {
	let before = version(&volume.symlink_metadata()?);
	for entry in fs::read_dir(volume)? {
		let e = entry?;
		match e.file_name().to_str() {
			Some(".space-reserve") if e.file_type()?.is_file() => (),
			Some("lost+found" | "operations" | "operation-output" | "scratch" | "image-root")
				if e.file_type()?.is_dir() && fs::read_dir(e.path())?.next().is_none() => {}
			_ => bail!("missing initialized upper"),
		}
	}
	ensure!(
		version(&volume.symlink_metadata()?) == before,
		"volume changed"
	);
	Ok(())
}
fn archive(volume: &Path, out: impl Write, offline: bool) -> Result<()> {
	directory(volume)?;
	let root = volume.join("upper");
	let mut tar = Builder::new(Count(out, 0));
	if offline && !root.try_exists()? {
		empty(volume)?
	} else {
		directory(&root)?;
		let mut walk = Walk::default();
		for verify in [false, true] {
			walk.visit(&root, Path::new("."), &mut tar, verify)?
		}
	}
	tar.finish()?;
	Ok(())
}
fn prune(volume: &Path, receipt: Value) -> Result<()> {
	let _lock = lease(volume, true)?;
	ensure!(receipt.is_object(), "invalid receipt");
	let root = volume.join("upper");
	if !root.try_exists()? && receipt.as_object().unwrap().is_empty() {
		return empty(volume);
	}
	directory(&root)?;
	let cache = volume.join("inherited");
	if cache.try_exists()? {
		directory(&cache)?;
		fs::remove_dir_all(cache)?
	}
	let mut links = HashMap::new();
	let mut dirs = vec![root.clone()];
	while let Some(dir) = dirs.pop() {
		for entry in fs::read_dir(&dir)? {
			let e = entry?;
			let p = e.path();
			let m = p.symlink_metadata()?;
			if m.is_dir() {
				if matches!(
					e.file_name().to_str(),
					Some(
						"node_modules"
							| "target" | ".venv" | "__pycache__"
							| "dist" | "build" | ".cache"
					)
				) {
					fs::remove_dir_all(p)?
				} else {
					dirs.push(p)
				}
			} else if let Ok(relative) = p.strip_prefix(root.join("work"))
				&& let Some(expected) = relative.to_str().and_then(|s| receipt.get(s))
			{
				let original = *links.entry((m.dev(), m.ino())).or_insert(ctime(&m));
				if expected
					.get("ctime_ns")
					.is_some_and(|v| !v.is_null() && v.as_i64() != Some(original))
				{
					continue;
				}
				let value = if expected.is_object() {
					expected.get("digest").context("missing digest")?
				} else {
					expected
				};
				if (m.file_type().is_char_device() && m.rdev() == 0 && value.is_null())
					|| (m.is_file() && value.as_str() == Some(&digest(&p)?))
				{
					fs::remove_file(p)?
				}
			}
		}
		File::open(dir)?.sync_all()?;
	}
	Ok(())
}
fn manifest(file: &Path, start: u64) -> Result<Value> {
	let mut f = regular(file)?;
	ensure!(start <= f.metadata()?.len(), "invalid offset");
	f.seek(SeekFrom::Start(start))?;
	let mut entries = vec![];
	let mut next = None;
	for entry in tar::Archive::new(f).entries()? {
		let mut e = entry?;
		let path = e.path()?.into_owned();
		if path == Path::new(".") {
			continue;
		}
		let name = path.strip_prefix(".").unwrap_or(&path);
		safe(name)?;
		let mut attrs = HashMap::new();
		if let Some(ext) = e.pax_extensions()? {
			for item in ext {
				let item = item?;
				attrs.insert(item.key()?.to_string(), item.value()?.to_string());
			}
		}
		let h = e.header();
		let t = h.entry_type();
		let link = e.link_name()?.map(|v| v.to_string_lossy().into_owned());
		let mut row = json!({"path":name});
		row["kind"] = json!(if t.is_file()
			|| t.is_hard_link() && attrs.contains_key("AIDASH.file_offset")
		{
			let (pos, size) = if t.is_file() {
				(start + e.raw_file_position(), e.size())
			} else {
				let pos = attrs["AIDASH.file_offset"].parse::<u64>()?;
				let size = attrs
					.get("AIDASH.file_size")
					.context("missing size")?
					.parse::<u64>()?;
				ensure!(
					pos.checked_add(size)
						.is_some_and(|v| v <= start + e.raw_header_position()),
					"invalid hardlink"
				);
				(pos, size)
			};
			row["offset"] = json!(pos);
			row["size"] = json!(size);
			"file"
		} else if t.is_character_special()
			&& h.device_major()? == Some(0)
			&& h.device_minor()? == Some(0)
		{
			"deleted"
		} else if t.is_dir() {
			if ["user", "trusted"].iter().any(|k| {
				attrs
					.get(&format!("AIDASH.xattr.{k}.overlay.opaque"))
					.is_some_and(|v| v == "eQ==")
			}) {
				"opaque"
			} else {
				"directory"
			}
		} else {
			"unsupported"
		});
		let xattrs: BTreeMap<_, _> = attrs
			.iter()
			.filter_map(|(k, v)| {
				k.strip_prefix("AIDASH.xattr.")
					.filter(|n| n.starts_with("user.") && !n.starts_with("user.overlay."))
					.map(|n| (n, v))
			})
			.collect();
		row["metadata"] = json!({
		"mode": h.mode()? & 0o7777,
		"uid": h.uid()?,
		"gid": h.gid()?,
		"mtime": match attrs.get("mtime"){Some(n)=>json!(n.parse::<f64>()?),None=>json!(h.mtime()?)},
		"ctime_ns": attrs.get("AIDASH.ctime_ns").map(|n|n.parse::<i64>()).transpose()?.filter(|n|*n!=0),
		"fifo": t.is_fifo(),
		"xattrs": xattrs,
		"symlink": link.as_ref().filter(|_|t.is_symlink()),
		"hardlink": link.as_ref().filter(|_|t.is_hard_link()).map(|s|s.strip_prefix("./").unwrap_or(s))
		});
		entries.push(row);
		if entries.len() == 512 {
			next = Some(start + e.raw_file_position() + e.size().div_ceil(512) * 512);
			break;
		}
	}
	Ok(json!({"entries":entries,"next":next}))
}
pub fn safe(p: &Path) -> Result<()> {
	ensure!(
		p.to_str()
			.is_some_and(|s| s.split('/').all(|part| !matches!(part, "" | "." | ".."))),
		"unsafe layer path"
	);
	Ok(())
}
pub fn run(args: &[&str]) -> Result<()> {
	let live = Path::new("/scratch-system");
	let offline = Path::new("/task-layer");
	match args {
		["create", volume, file] => {
			let dest = Path::new(file);
			let parent = dest.parent().context("missing destination")?;
			directory(parent)?;
			let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
			archive(Path::new(volume), &mut tmp, false)?;
			tmp.as_file().sync_all()?;
			let result = CheckpointObservation {
				local: true,
				digest: Some(digest(tmp.path())?),
				bytes: Some(tmp.as_file().metadata()?.len()),
				versions: None,
			};
			tmp.persist(dest)?;
			File::open(parent)?.sync_all()?;
			println!("{}", json!(result))
		}
		[] => archive(live, io::stdout().lock(), false)?,
		["wait", seconds] => sleep(Duration::from_secs(seconds.parse()?)),
		["archive", volume] => archive(Path::new(volume), io::stdout().lock(), false)?,
		["manifest", file, offset] => println!(
			"{}",
			json!(serde_json::from_value::<LayerManifest>(manifest(
				Path::new(file),
				offset.parse()?
			)?)?)
		),
		["restore", volume, file] => restore(Path::new(volume), Path::new(file))?,
		["prune", volume] => prune(Path::new(volume), serde_json::from_reader(io::stdin())?)?,
		["read", file, offset, size] => {
			let mut f = regular(Path::new(file))?;
			let offset = offset.parse()?;
			let size = size.parse()?;
			ensure!(
				offset <= f.metadata()?.len() && (1..=1 << 20).contains(&size),
				"invalid archive range"
			);
			f.seek(SeekFrom::Start(offset))?;
			let mut data = vec![];
			f.take(size).read_to_end(&mut data)?;
			println!(
				"{}",
				json!(LayerChunk {
					data: B64.encode(data)
				})
			);
		}
		[
			action @ ("prune-layer" | "read-layer" | "usage-layer"),
			binding,
			deadline,
		] => {
			ensure!(
				serde_json::from_str::<Value>(binding)?
					== serde_json::from_str::<Value>(&env::var("AIDASH_CHECKPOINT_PLACEMENT")?)?
					&& now() < deadline.parse::<u64>()? as f64,
				"stale checkpoint reader generation"
			);
			if *action == "read-layer" {
				return archive(offline, io::stdout().lock(), true);
			}
			if *action == "prune-layer" {
				prune(offline, serde_json::from_reader(io::stdin())?)?
			}
			let mut stats = unsafe { std::mem::zeroed::<libc::statvfs>() };
			check(unsafe { libc::statvfs(c"/task-layer".as_ptr(), &mut stats) })?;
			println!(
				"{}",
				json!({"bytes":u128::from(stats.f_blocks-stats.f_bfree)*u128::from(stats.f_frsize)})
			);
		}
		_ => bail!("invalid checkpoint operation"),
	}
	Ok(())
}

pub fn special(p: &Path, fifo: bool) -> Result<()> {
	let s = std::ffi::CString::new(p.as_os_str().as_encoded_bytes())?;
	check(unsafe {
		if fifo {
			libc::mkfifo(s.as_ptr(), 0o600)
		} else {
			libc::mknod(s.as_ptr(), libc::S_IFCHR, 0)
		}
	})?;
	Ok(())
}
pub fn metadata(p: &Path, item: &Value, inherited: bool) -> Result<()> {
	let num =
		|k: &str| -> Result<u32> { Ok(item[k].as_u64().context("invalid metadata")?.try_into()?) };
	std::os::unix::fs::lchown(p, Some(num("uid")?), Some(num("gid")?))?;
	if !p.symlink_metadata()?.is_symlink() {
		fs::set_permissions(p, fs::Permissions::from_mode(num("mode")? & 0o7777))?;
		for (k, v) in item["xattrs"].as_object().context("invalid attributes")? {
			ensure!(
				!inherited || k.starts_with("user.") && !k.starts_with("user.overlay."),
				"invalid inherited attribute"
			);
			xattr::set(p, k, &B64.decode(v.as_str().context("invalid attribute")?)?)?;
		}
	}
	let stamp = item["mtime"].as_f64().context("invalid timestamp")?;
	let mut secs = stamp.floor() as i64;
	let mut nanos = ((stamp - stamp.floor()) * 1e9).round() as u32;
	if nanos >= 1_000_000_000 {
		secs = secs.saturating_add(1);
		nanos = 0;
	}
	let ts = filetime::FileTime::from_unix_time(secs, nanos);
	filetime::set_symlink_file_times(p, ts, ts)?;
	Ok(())
}
fn sync_dirs_bottom_up(root: &Path) -> Result<()> {
	for entry in fs::read_dir(root)? {
		let entry = entry?;
		if entry.file_type()?.is_dir() {
			sync_dirs_bottom_up(&entry.path())?;
		}
	}
	open(root)?.sync_all()?;
	Ok(())
}
fn restore(volume: &Path, file: &Path) -> Result<()> {
	let _lock = lease(volume, true)?;
	let stage = tempfile::tempdir_in(volume)?;
	let mut dirs = vec![];
	let mut input = regular(file)?;
	let size = input.metadata()?.len();
	ensure!(size >= 1024 && size % 512 == 0, "truncated snapshot");
	input.seek(SeekFrom::End(-1024))?;
	let mut trailer = [0u8; 1024];
	input.read_exact(&mut trailer)?;
	ensure!(trailer == [0; 1024], "missing tar terminator");
	input.rewind()?;
	for entry in tar::Archive::new(input).entries()? {
		let mut e = entry?;
		let name = e.path()?.into_owned();
		let p = if name == Path::new(".") {
			stage.path().to_owned()
		} else {
			let relative = name.strip_prefix(".").unwrap_or(&name);
			safe(relative)?;
			let p = stage.path().join(relative);
			directory(p.parent().unwrap())?;
			p
		};
		let mut attrs = json!({});
		let mut stamp = e.header().mtime()? as f64;
		if let Some(ext) = e.pax_extensions()? {
			for field in ext {
				let field = field?;
				if let Some(key) = field.key()?.strip_prefix("AIDASH.xattr.") {
					attrs[key] = json!(field.value()?)
				}
				if field.key()? == "mtime" {
					stamp = field.value()?.parse()?
				}
			}
		}
		let h = e.header();
		let t = h.entry_type();
		let meta =
			json!({"mode":h.mode()?,"uid":h.uid()?,"gid":h.gid()?,"mtime":stamp,"xattrs":attrs});
		if t.is_dir() {
			mkdir(&p)?;
			dirs.push((p, meta));
			continue;
		}
		let mut opened = None;
		if t.is_file() {
			ensure!(
				e.raw_file_position()
					.checked_add(e.size())
					.is_some_and(|end| end <= size - 1024),
				"truncated file"
			);
			let mut f = File::create_new(&p)?;
			ensure!(io::copy(&mut e, &mut f)? == e.size(), "short member");
			opened = Some(f);
		} else if t.is_hard_link() {
			let first = e.link_name()?.context("missing hardlink")?;
			let first = first.strip_prefix(".").unwrap_or(&first);
			safe(first)?;
			let src = stage.path().join(first);
			directory(src.parent().unwrap())?;
			regular(&src)?;
			fs::hard_link(src, p)?;
			continue;
		} else if t.is_symlink() {
			std::os::unix::fs::symlink(e.link_name()?.context("missing link")?, &p)?
		} else if t.is_fifo()
			|| t.is_character_special()
				&& h.device_major()? == Some(0)
				&& h.device_minor()? == Some(0)
		{
			special(&p, t.is_fifo())?
		} else {
			bail!("unsupported layer device")
		}
		metadata(&p, &meta, false)?;
		if let Some(f) = opened {
			f.sync_all()?;
		}
	}
	for (p, meta) in dirs.into_iter().rev() {
		let dir_fd = open(&p)?;
		metadata(&p, &meta, false)?;
		dir_fd.sync_all()?;
	}
	publish_tree(stage, volume, "upper")
}
pub fn publish_tree(stage: tempfile::TempDir, volume: &Path, name: &str) -> Result<()> {
	sync_dirs_bottom_up(stage.path())?;
	let dest = volume.join(name);
	if dest.try_exists()? {
		directory(&dest)?;
		#[cfg(target_os = "linux")]
		{
			let path = |p: &Path| std::ffi::CString::new(p.as_os_str().as_encoded_bytes());
			let (a, b) = (path(stage.path())?, path(&dest)?);
			check(unsafe {
				libc::syscall(
					libc::SYS_renameat2,
					libc::AT_FDCWD,
					a.as_ptr(),
					libc::AT_FDCWD,
					b.as_ptr(),
					libc::RENAME_EXCHANGE,
				) as i32
			})?;
		}
		#[cfg(target_os = "macos")]
		{
			let path = |p: &Path| std::ffi::CString::new(p.as_os_str().as_encoded_bytes());
			let (a, b) = (path(stage.path())?, path(&dest)?);
			check(unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) })?;
		}
	} else {
		fs::rename(stage.path(), dest)?
	}
	File::open(volume)?.sync_all()?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn pax_mtime_preserves_signed_pre_epoch_fractions() {
		assert_eq!(format_pax_mtime(-1, 500_000_000), "-0.500000000");
		assert_eq!(format_pax_mtime(-2, 750_000_000), "-1.250000000");
		assert_eq!(format_pax_mtime(-1, 0), "-1.000000000");
		assert_eq!(format_pax_mtime(0, 0), "0.000000000");
		assert_eq!(
			format_pax_mtime(1_700_000_000, 250_000_000),
			"1700000000.250000000"
		);
	}
}
