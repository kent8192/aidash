//! Guard processes share the lock, pins, and install journal.
use super::*;
use sha2::{Digest, Sha256};
use std::{collections::HashSet, io::BufRead};

fn run_copy(cmd: &mut Command, seconds: u64) -> Result<()> {
	let mut err = tempfile::tempfile()?;
	let mut child = cmd
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(err.try_clone()?)
		.spawn()?;
	let Some(status) = child.wait_timeout(Duration::from_secs(seconds))? else {
		let _ = child.kill();
		child.wait()?;
		bail!("cache copy timed out")
	};
	if !status.success() {
		err.rewind()?;
		let mut reader = io::BufReader::new(err);
		let mut line = Vec::new();
		while reader.read_until(b'\n', &mut line)? > 0 {
			let text = String::from_utf8_lossy(&line);
			let lower = text.to_ascii_lowercase();
			if lower.contains("no space left on device") || lower.contains("disk quota exceeded") {
				return Err(GuardError::CacheFull(text.trim().to_owned()));
			}
			line.clear();
		}
		bail!("cache copy failed ({status})")
	}
	Ok(())
}

fn hash(bytes: &[u8]) -> String {
	hex::encode(Sha256::digest(bytes))
}
fn space_key(space: &str, version: &str) -> Result<String> {
	Ok(format!("spaces/{}/{}", uuid(space)?, digest(version)?))
}
fn image_key(reference: &str) -> Result<String> {
	host::image(reference)?;
	let (_, sha) = reference
		.split_once("@sha256:")
		.context("digest-pinned image required")?;
	Ok(format!("images/{}/rootfs", digest(sha)?))
}
fn validate_key(key: &str) -> Result<&str> {
	match key.split('/').collect::<Vec<_>>().as_slice() {
		["packages", space, "data"] => {
			uuid(space)?;
		}
		["images", sha, "rootfs"] => {
			digest(sha)?;
		}
		["spaces", space, version] => {
			space_key(space, version)?;
		}
		_ => bail!("invalid cache metadata path"),
	}
	Ok(key)
}
fn host_command() -> Command {
	let mut cmd = Command::new("/usr/bin/nsenter");
	cmd.args(["--target", "1", "--mount", "--root", "--wd=/"])
		.env("LC_ALL", "C");
	cmd
}
fn allocated(path: &Path, on_host: bool) -> Result<u64> {
	let mut cmd = if on_host {
		let mut cmd = host_command();
		cmd.arg("du");
		cmd
	} else {
		Command::new("/usr/bin/du")
	};
	let bytes = run(cmd.args(["-sk", "--"]).arg(path), 300)?;
	std::str::from_utf8(&bytes)?
		.split_whitespace()
		.next()
		.context("du output")?
		.parse::<u64>()?
		.checked_mul(1024)
		.context("size overflow")
}
struct Cache {
	dir: PathBuf,
	limit: u64,
	_lock: File,
}
fn finish_image_copy(copied: Result<()>, unmounted: Result<()>) -> Result<()> {
	if let Err(unmount_err) = unmounted {
		return match copied {
			Err(copy_err) => {
				bail!("image source unmount failed ({unmount_err}) after copy error ({copy_err})")
			}
			Ok(()) => Err(unmount_err),
		};
	}
	copied
}

impl Cache {
	fn open(dir: PathBuf, limit: u64) -> Result<Self> {
		ensure!(
			dir.is_absolute() && dir != Path::new("/") && limit > 0,
			"invalid cache configuration"
		);
		fs::create_dir_all(&dir)?;
		let guard = lock(&dir.join(".lock"), true)?;
		let cache = Self {
			dir,
			limit,
			_lock: guard,
		};
		cache.mkdir("metadata")?;
		cache.mkdir("pins")?;
		for abandoned in [".evicted", ".installing"] {
			let path = cache.dir.join(abandoned);
			if path.try_exists()? {
				fs::remove_dir_all(path)?
			}
		}
		let journal = cache.dir.join(".install.json");
		if let Some(row) = optional(load(&journal))? {
			let key = validate_key(field(&row, "path")?)?;
			if cache.exists(key)? {
				save(&cache.marker(key), &row)?
			}
			fs::remove_file(journal)?;
		}
		Ok(cache)
	}
	// Cache-owned ancestors must never redirect a privileged write or eviction.
	fn mkdir(&self, key: &str) -> Result<PathBuf> {
		let mut path = self.dir.clone();
		for part in key.split('/') {
			path.push(part);
			match fs::create_dir(&path) {
				Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
					ensure!(path.symlink_metadata()?.is_dir(), "unsafe cache directory")
				}
				other => other?,
			}
		}
		Ok(path)
	}
	fn exists(&self, key: &str) -> Result<bool> {
		let mut path = self.dir.clone();
		for part in key.split('/') {
			path.push(part);
			let Some(metadata) = optional(path.symlink_metadata().map_err(Into::into))? else {
				return Ok(false);
			};
			ensure!(metadata.is_dir(), "unsafe cache directory")
		}
		Ok(true)
	}
	fn marker(&self, key: &str) -> PathBuf {
		self.dir
			.join("metadata")
			.join(format!("{}.json", hash(key.as_bytes())))
	}
	fn json_files(&self, name: &str) -> Result<Vec<PathBuf>> {
		let mut files = Vec::new();
		for entry in fs::read_dir(self.dir.join(name))? {
			let path = entry?.path();
			if path.extension().is_some_and(|e| e == "json") {
				files.push(path)
			}
		}
		Ok(files)
	}
	fn pins(&self) -> Result<HashSet<String>> {
		let mut pinned = HashSet::new();
		for path in self.json_files("pins")? {
			let uid = uuid(
				path.file_stem()
					.and_then(|s| s.to_str())
					.context("pin name")?,
			)?;
			let refs = load(&path)?;
			let active = pods().join(uid).try_exists()?;
			for item in refs.as_array().context("invalid pins")? {
				let key = validate_key(item.as_str().context("pin reference")?)?;
				if active {
					pinned.insert(key.to_owned());
				} else if key.starts_with("packages/") {
					let marker = self.marker(key);
					if let Some(mut row) = optional(load(&marker))? {
						row["used_at"] = json!(now());
						save(&marker, &row)?;
					}
				}
			}
			if !active {
				fs::remove_file(path)?
			}
		}
		Ok(pinned)
	}
	fn reserve(&self, size: u64, free: u64, extra: &[String]) -> Result<()> {
		let mut pinned = self.pins()?;
		pinned.extend(extra.iter().cloned());
		let mut rows = Vec::new();
		let mut total = size;
		for marker in self.json_files("metadata")? {
			let row = load(&marker)?;
			let key = validate_key(field(&row, "path")?)?;
			ensure!(marker == self.marker(key), "metadata identity mismatch");
			if !self.exists(key)? {
				fs::remove_file(marker)?;
				continue;
			}
			let package = key.starts_with("packages/");
			let bytes = if package {
				allocated(&self.dir.join(key), false)?
			} else {
				row["size"].as_u64().context("cache entry size")?
			};
			total = total.checked_add(bytes).context("cache size overflow")?;
			if !pinned.contains(key) {
				rows.push((
					!package,
					row["used_at"].as_f64().context("cache timestamp")?,
					key.to_owned(),
					bytes,
					marker,
				))
			}
		}
		rows.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
		let stat = unix::statvfs(&self.dir)?;
		let mut needed = total
			.saturating_sub(self.limit)
			.max(free.saturating_sub(stat.f_frsize.saturating_mul(stat.f_bavail)));
		for (_, _, key, bytes, marker) in rows {
			if needed == 0 {
				break;
			}
			let trash = self.dir.join(".evicted");
			fs::rename(self.dir.join(key), &trash)?;
			fs::remove_file(marker)?;
			fs::remove_dir_all(trash)?;
			needed = needed.saturating_sub(bytes);
		}
		if needed != 0 {
			return Err(io::Error::from_raw_os_error(libc::ENOSPC).into());
		}
		Ok(())
	}
	fn pin(&self, r: &V) -> Result<()> {
		let uid = uuid(field(r, "uid")?)?;
		ensure!(
			pods().join(uid).symlink_metadata()?.is_dir(),
			"local kubelet Pod required"
		);
		let space = uuid(field(r, "space")?)?;
		let package = format!("packages/{space}/data");
		let mut refs = vec![space_key(space, field(r, "version")?)?, package.clone()];
		for key in ["patch_version", "inherited_version"] {
			if r.get(key).is_some() {
				refs.push(space_key(space, field(r, key)?)?)
			}
		}
		if field(r, "source")? == "nodeCache" {
			refs.push(image_key(field(r, "image")?)?)
		}
		self.reserve(0, 4 * unix::statvfs(&self.dir)?.f_frsize, &refs)?;
		save(&self.dir.join(format!("pins/{uid}.json")), &json!(refs))?;
		for name in ["cargo-registry", "cargo-git"] {
			self.mkdir(&format!("{package}/{name}"))?;
		}
		save(
			&self.marker(&package),
			&json!({"path":package,"size":0,"used_at":now()}),
		)?;
		self.reserve(0, 0, &[])
	}
	fn install(&self, key: &str, fill: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
		let marker = self.marker(key);
		if self.exists(key)?
			&& let Some(mut row) = optional(load(&marker))?
		{
			ensure!(row["path"] == key, "cache marker mismatch");
			row["used_at"] = json!(now());
			return save(&marker, &row);
		}
		let parent = self.mkdir(key.rsplit_once('/').context("cache key")?.0)?;
		let stage = self.mkdir(".installing")?;
		let journal = self.dir.join(".install.json");
		let result = (|| {
			fill(&stage)?;
			let size = allocated(&stage, false)?;
			self.reserve(size, 0, &[])?;
			let row = json!({"path":key,"size":size,"used_at":now()});
			save(&journal, &row)?;
			fs::rename(&stage, self.dir.join(key))?;
			File::open(parent)?.sync_all()?;
			save(&marker, &row)?;
			fs::remove_file(journal)?;
			Ok(())
		})();
		if result.is_err() {
			let _ = fs::remove_dir_all(stage);
		}
		result
	}
	fn copy_image_into(
		&self,
		size: u64,
		mut copy_cmd: Command,
		timeout_seconds: u64,
	) -> Result<()> {
		self.reserve(size, size, &[])?;
		run_copy(&mut copy_cmd, timeout_seconds)
	}
	fn image(&self, image: &str) -> Result<()> {
		self.install(&image_key(image)?, |stage| {
			let source = self.mkdir(".image-source")?;
			let ctr = host::ctr()?;
			let images = || {
				let mut cmd = host_command();
				cmd.args([&ctr, "--namespace", "k8s.io", "images"]);
				cmd
			};
			let unmount = || run(images().arg("unmount").arg(&source), 120);
			if run(
				host_command().args(["mountpoint", "-q", "--"]).arg(&source),
				30,
			)
			.is_ok()
			{
				unmount()?;
			}
			run(images().args(["mount", image]).arg(&source), 300)?;
			let copied = (|| -> Result<()> {
				let size = allocated(&source, true)?;
				let mut copy_cmd = host_command();
				copy_cmd
					.args(["cp", "-a", "--"])
					.arg(source.join("."))
					.arg(stage);
				self.copy_image_into(size, copy_cmd, 1200)
			})();
			let unmounted = unmount().map(|_| ());
			finish_image_copy(copied, unmounted)
		})
	}
	fn space(
		&self,
		key: &str,
		manifest: &V,
		stream: &mut impl Read,
		reply: &mut impl Write,
	) -> Result<()> {
		let paths = manifest
			.as_object()
			.context("invalid Space Base manifest")?;
		for (path, sha) in paths {
			relative(path)?;
			ensure!(
				!path
					.match_indices('/')
					.any(|(i, _)| paths.contains_key(&path[..i])),
				"file used as directory"
			);
			digest(sha.as_str().context("blob digest")?)?;
		}
		// Only the lock holder that must fill the stage requests blob bytes.
		let mut hit = true;
		self.install(key, |stage| {
			hit = false;
			reply.write_all(b"send\n")?;
			reply.flush()?;
			let work = stage.join("work");
			fs::create_dir(&work)?;
			let mut consumed = 0u64;
			let mut buffer = vec![0u8; 1 << 20];
			// preserve_order keeps the wire order of the manifest.
			for (name, expected) in paths {
				let mut length = [0; 8];
				stream.read_exact(&mut length)?;
				let size = u64::from_be_bytes(length);
				consumed = consumed.checked_add(size).context("blob size overflow")?;
				self.reserve(consumed, size, &[])?;
				let target = work.join(name);
				fs::create_dir_all(target.parent().context("blob parent")?)?;
				let mut out = File::create_new(target)?;
				let mut input = (&mut *stream).take(size);
				let mut hash = Sha256::new();
				while input.limit() > 0 {
					let n = input.read(&mut buffer)?;
					ensure!(n != 0, "incomplete Space Base file");
					hash.update(&buffer[..n]);
					out.write_all(&buffer[..n])?;
				}
				ensure!(
					*expected == hex::encode(hash.finalize()),
					"Space Base file digest mismatch"
				);
				out.sync_all()?;
			}
			Ok(())
		})?;
		if hit {
			reply.write_all(b"hit\n")?;
			reply.flush()?;
		}
		Ok(())
	}
}
pub fn execute(op: &str) -> Result<()> {
	let dir = PathBuf::from(env::var("AIDASH_NODE_CACHE")?);
	let limit = env::var("AIDASH_NODE_CACHE_BYTES")?.parse::<u64>()?;
	let mut input = io::stdin().lock();
	if matches!(op, "space" | "put" | "space-stream") {
		let mut header = Vec::new();
		(&mut input).take(8192).read_until(b'\n', &mut header)?;
		ensure!(header.ends_with(b"\n"), "invalid Space Base header");
		let r: V = serde_json::from_slice(&header)?;
		let size = number(&r, "manifest_bytes")?;
		ensure!((2..=limit).contains(&size), "invalid manifest size");
		let version = field(&r, "version")?;
		let key = space_key(field(&r, "space")?, version)?;
		let mut manifest = Vec::new();
		(&mut input).take(size).read_to_end(&mut manifest)?;
		ensure!(
			manifest.len() as u64 == size && hash(&manifest) == version,
			"Space Base manifest digest mismatch"
		);
		let cache = Cache::open(dir, limit)?;
		let manifest = serde_json::from_slice(&manifest)?;
		return if op == "space-stream" {
			cache.space(&key, &manifest, &mut input, &mut io::stdout().lock())
		} else {
			cache.space(&key, &manifest, &mut input, &mut io::sink())
		};
	}
	let r: V = if op == "sweep" {
		V::Null
	} else {
		serde_json::from_reader(input.take(131072))?
	};
	let cache = Cache::open(dir, limit)?;
	match op {
		"sweep" => cache.reserve(0, 0, &[]),
		"pin" => cache.pin(&r),
		"unpin" => {
			let uid = uuid(field(&r, "uid")?)?;
			optional(
				fs::remove_file(cache.dir.join(format!("pins/{uid}.json"))).map_err(Into::into),
			)?;
			Ok(())
		}
		"image" => cache.image(field(&r, "image")?),
		"has" => {
			let key = space_key(field(&r, "space")?, field(&r, "version")?)?;
			println!(
				"{}",
				json!({"has":cache.exists(&key)?&&cache.marker(&key).is_file()})
			);
			Ok(())
		}
		_ => bail!("unknown cache command"),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn locked_space_decision_preserves_a_winning_install() {
		let tmp = tempfile::tempdir().unwrap();
		let open = || Cache::open(tmp.path().to_path_buf(), 64 << 20).unwrap();
		let blob = vec![17u8; (2 << 20) + 1];
		let manifest = json!({"input":hash(&blob)});
		let key = space_key(
			"00000000-0000-0000-0000-000000000001",
			&hash(&serde_json::to_vec(&manifest).unwrap()),
		)
		.unwrap();
		assert!(!open().exists(&key).unwrap());
		// A second guard wins after the first caller saw a miss.
		let mut framed = (blob.len() as u64).to_be_bytes().to_vec();
		framed.extend_from_slice(&blob);
		let mut reply = Vec::new();
		open()
			.space(&key, &manifest, &mut framed.as_slice(), &mut reply)
			.unwrap();
		assert_eq!(reply, b"send\n");
		let cache = open();
		let marker = load(&cache.marker(&key)).unwrap();
		reply.clear();
		let mut unread = framed.as_slice();
		cache
			.space(&key, &manifest, &mut unread, &mut reply)
			.unwrap();
		assert_eq!(reply, b"hit\n");
		assert_eq!(unread.len(), framed.len());
		let after = load(&cache.marker(&key)).unwrap();
		assert_eq!(after["path"], key);
		assert_eq!(after["size"], marker["size"]);
		assert_eq!(
			fs::read(cache.dir.join(key).join("work/input")).unwrap(),
			blob
		);
	}

	#[test]
	fn copy_capacity_refusal_after_reserve_returns_typed_cache_full_and_exit_75() {
		let tmp = tempfile::tempdir().unwrap();
		let cache = Cache::open(tmp.path().to_path_buf(), 64 << 20).unwrap();
		let key = format!("images/{}/rootfs", "a".repeat(64));

		for (label, script) in [
			(
				"enospc_after_large_stderr",
				"i=0; while [ $i -lt 300 ]; do echo 'cp: warning noise line 012345678901234567890123456789' >&2; i=$((i+1)); done; echo 'cp: error writing foo: No space left on device' >&2; exit 1",
			),
			(
				"edquot",
				"echo 'cp: error writing bar: Disk quota exceeded' >&2; exit 1",
			),
		] {
			let err = cache
				.install(&key, |_stage| {
					let mut cmd = Command::new("/bin/sh");
					cmd.args(["-c", script]);
					cache.copy_image_into(1024, cmd, 30)
				})
				.expect_err(label);
			assert!(
				err.is_cache_full(),
				"{label}: expected CacheFull, got {err}"
			);
			assert_eq!(
				exit_status_for_error(&["node-cache", "image"], &err),
				75,
				"{label}: expected exit 75"
			);
			assert!(!cache.exists(&key).unwrap(), "{label}: must not publish");
			assert!(!tmp.path().join(".installing").exists());
		}

		let other_err = cache
			.install(&key, |_stage| {
				let mut cmd = Command::new("/bin/sh");
				cmd.args([
					"-c",
					"echo 'cp: cannot open source: Permission denied' >&2; exit 1",
				]);
				cache.copy_image_into(1024, cmd, 30)
			})
			.expect_err("permission denied");
		assert!(
			!other_err.is_cache_full(),
			"non-capacity failure must not map to CacheFull"
		);
		assert_eq!(
			exit_status_for_error(&["node-cache", "image"], &other_err),
			1
		);
		assert!(!cache.exists(&key).unwrap());
	}

	#[test]
	fn unmount_failure_overrides_cache_full_and_clean_unmount_allows_retry() {
		let tmp = tempfile::tempdir().unwrap();
		let cache = Cache::open(tmp.path().to_path_buf(), 64 << 20).unwrap();
		let key = format!("images/{}/rootfs", "b".repeat(64));

		let both_failed = cache
			.install(&key, |_stage| {
				let mut cmd = Command::new("/bin/sh");
				cmd.args([
					"-c",
					"echo 'cp: error writing a: No space left on device' >&2; exit 1",
				]);
				let copied = cache.copy_image_into(1024, cmd, 30);
				let unmounted: Result<()> = Err(GuardError::msg("unmount busy"));
				finish_image_copy(copied, unmounted)
			})
			.expect_err("unmount failure must propagate");
		assert!(!both_failed.is_cache_full());
		assert_eq!(
			exit_status_for_error(&["node-cache", "image"], &both_failed),
			1
		);
		let msg = both_failed.to_string();
		assert!(
			msg.contains("unmount busy") && msg.contains("No space left on device"),
			"{msg}"
		);
		assert!(!cache.exists(&key).unwrap());

		let clean_unmount_full = cache
			.install(&key, |_stage| {
				let mut cmd = Command::new("/bin/sh");
				cmd.args([
					"-c",
					"echo 'cp: error writing a: Disk quota exceeded' >&2; exit 1",
				]);
				let copied = cache.copy_image_into(1024, cmd, 30);
				finish_image_copy(copied, Ok(()))
			})
			.expect_err("copy capacity failure");
		assert!(clean_unmount_full.is_cache_full());
		assert_eq!(
			exit_status_for_error(&["node-cache", "image"], &clean_unmount_full),
			75
		);
		assert!(!cache.exists(&key).unwrap());

		// A subsequent install proceeds cleanly after the failed copy + clean unmount.
		cache
			.install(&key, |stage| {
				fs::write(stage.join("ok"), b"ready")?;
				Ok(())
			})
			.unwrap();
		assert!(cache.exists(&key).unwrap());
	}
}
