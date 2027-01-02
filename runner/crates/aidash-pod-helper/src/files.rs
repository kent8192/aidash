use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use rustix::{
	fs::{self as at, AtFlags, FileType, Mode, OFlags},
	io::Errno,
};
use sha2::{Digest, Sha256};
use std::io::{Seek, SeekFrom};
mod patch;
mod walk;
const MB: u64 = 1 << 20;
const INVALID: &str = "invalid path component";
const UNCERTAIN: &str = "patch receipt unavailable; effect is uncertain";
/// A receipt saved before the files changed and never completed.
const INCOMPLETE: &str = "patch receipt incomplete; the patch may be partly applied";
/// The patch was claimed before a Thread was wiped from the volume.
const WIPED: &str = "a Thread was wiped after this patch was claimed";
fn string(v: &Value) -> Result<&str> {
	v.as_str().context("expected string")
}
fn number(v: &Value) -> Result<u64> {
	v.as_u64().context("expected nonnegative integer")
}
fn validate(path: &str) -> Result<()> {
	ensure!(
		!path.contains('\0')
			&& path
				.split('/')
				.all(|p| !matches!(p, "" | "." | "..") && p.len() <= 255),
		INVALID
	);
	Ok(())
}
fn run_id(q: &Value) -> Result<&str> {
	let run = string(&q["run_id"])?;
	ensure!((1..=256).contains(&run.chars().count()), "invalid run_id");
	Ok(run)
}
fn lock(path: &Path) -> Result<File> {
	let f = File::options()
		.create(true)
		.truncate(false)
		.read(true)
		.write(true)
		.mode(0o600)
		.custom_flags(libc::O_NOFOLLOW)
		.open(path)?;
	f.lock()?;
	Ok(f)
}
fn dir(root: &File, path: &str, create: bool) -> Result<File> {
	open_dir(root, path, create.then_some(0o755))
}
pub(crate) fn open_dir(root: &File, path: &str, create: Option<u32>) -> Result<File> {
	let mut f = root.try_clone()?;
	if path != "." {
		validate(path)?;
		for part in path.split('/') {
			if let Some(mode) = create {
				match at::mkdirat(&f, part, Mode::from_raw_mode(mode as _)) {
					Ok(()) | Err(Errno::EXIST) => (),
					Err(e) => return Err(e.into()),
				}
			}
			f = at::openat(
				f,
				part,
				OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
				Mode::empty(),
			)?
			.into();
		}
	}
	Ok(f)
}
fn parent<'a>(root: &File, path: &'a str, create: bool) -> Result<(File, &'a str)> {
	validate(path)?;
	let (p, name) = path.rsplit_once('/').unwrap_or((".", path));
	Ok((dir(root, p, create)?, name))
}
fn file(d: &File, name: &str) -> Result<File> {
	let f = File::from(at::openat(
		d,
		name,
		OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
		Mode::empty(),
	)?);
	ensure!(f.metadata()?.is_file(), INVALID);
	Ok(f)
}
fn existing(d: &File, name: &str) -> Result<Option<u32>> {
	match at::statat(d, name, AtFlags::SYMLINK_NOFOLLOW) {
		Ok(st) => {
			ensure!(
				FileType::from_raw_mode(st.st_mode) == FileType::RegularFile,
				INVALID
			);
			let mode = st.st_mode;
			#[cfg(not(target_os = "linux"))]
			let mode = u32::from(mode);
			Ok(Some(mode & 0o777))
		}
		Err(Errno::NOENT) => Ok(None),
		Err(e) => Err(e.into()),
	}
}
fn remove(d: &File, name: &str) -> Result<()> {
	at::unlinkat(d, name, AtFlags::empty())?;
	Ok(())
}
fn random_name() -> String {
	use std::hash::{BuildHasher, RandomState};
	format!(".aidash-{:016x}", RandomState::new().hash_one(()))
}
struct Temp {
	d: File,
	name: String,
}
impl Drop for Temp {
	fn drop(&mut self) {
		let _ = remove(&self.d, &self.name);
	}
}
fn stage(d: &File, mode: u32, mut source: impl Read) -> Result<Temp> {
	let name = random_name();
	let mut f = File::from(at::openat(
		d,
		name.as_str(),
		OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW,
		Mode::from_raw_mode(0o600),
	)?);
	let tmp = Temp {
		d: d.try_clone()?,
		name,
	};
	io::copy(&mut source, &mut f)?;
	f.set_permissions(fs::Permissions::from_mode(mode))?;
	f.sync_all()?;
	Ok(tmp)
}
fn write(root: &File, state: &Path, q: &Value) -> Result<Value> {
	let path = string(&q["path"])?;
	validate(path)?;
	let key = format!("{:x}", Sha256::digest(format!("{}\0{path}", run_id(q)?)));
	let offset = number(&q["offset"])?;
	let publish = q["final"].as_bool().context("invalid final")?;
	let data = STANDARD.decode(string(&q["data"])?)?;
	let mode = q["mode"].as_u64();
	ensure!(
		(q["mode"].is_null() || mode.is_some_and(|m| m <= 0o777)) && data.len() <= MB as usize,
		"invalid write chunk"
	);
	mkdir(state)?;
	let (d, name) = parent(root, path, true)?;
	let _guard = lock(&state.join(format!("{key}.lock")))?;
	let tmp = state.join(format!("{key}.tmp"));
	let mut f = File::options()
		.create(true)
		.write(true)
		.read(true)
		.mode(0o600)
		.truncate(offset == 0)
		.custom_flags(libc::O_NOFOLLOW)
		.open(&tmp)?;
	ensure!(
		f.seek(SeekFrom::End(0))? == offset,
		"write offset does not match staged size"
	);
	f.write_all(&data)?;
	if publish {
		let old = existing(&d, name)?;
		let mode = mode.map(|m| m as u32).or(old).unwrap_or(0o644);
		f.set_permissions(fs::Permissions::from_mode(mode))?;
		f.sync_all()?;
		match at::renameat(at::CWD, &tmp, &d, name) {
			Ok(()) => (),
			Err(Errno::XDEV) => {
				f.rewind()?;
				let local = stage(&d, mode, f)?;
				at::renameat(&d, local.name.as_str(), &d, name)?;
				fs::remove_file(tmp)?
			}
			Err(e) => return Err(e.into()),
		}
		d.sync_all()?;
	} else {
		f.sync_all()?
	}
	Ok(json!({"size":offset+data.len() as u64}))
}
fn clear(d: &File, name: &std::ffi::CStr) -> Result<()> {
	match at::openat(d, name, OFlags::DIRECTORY | OFlags::NOFOLLOW, Mode::empty()) {
		Ok(fd) => {
			let child = File::from(fd);
			for entry in at::Dir::read_from(&child)? {
				let e = entry?;
				if !matches!(e.file_name().to_bytes(), b"." | b"..") {
					clear(&child, e.file_name())?
				}
			}
			at::unlinkat(d, name, AtFlags::REMOVEDIR)?
		}
		Err(Errno::NOENT) => (),
		Err(Errno::NOTDIR | Errno::LOOP) => at::unlinkat(d, name, AtFlags::empty())?,
		Err(e) => return Err(e.into()),
	}
	Ok(())
}
/// Move just the tree this ticket claimed out of the guest before deleting
/// it. A crash after the rename leaves the same tree to finish on retry.
fn wipe_thread(root: &File, state: &Path, id: &str, ticket: &str) -> Result<()> {
	ensure!(
		!ticket.is_empty() && ticket.bytes().all(|b| b.is_ascii_digit()),
		INVALID
	);
	let digest = format!("{:x}", Sha256::digest(ticket.as_bytes()));
	let name = format!("wipe-{id}-{digest}");
	let pending = format!("{name}.pending");
	let receipt = state.join(&name);
	let target = File::open(state)?;
	if !receipt.try_exists()? {
		if let Err(error) = state.join(&pending).symlink_metadata() {
			if error.kind() != io::ErrorKind::NotFound {
				return Err(error.into());
			}
			match dir(root, "threads", false) {
				Ok(source) => match at::renameat(&source, id, &target, pending.as_str()) {
					Ok(()) => source.sync_all()?,
					Err(Errno::NOENT) => (),
					Err(error) => return Err(error.into()),
				},
				Err(error) if errno(&error) == Some(libc::ENOENT) => (),
				Err(error) => return Err(error),
			}
			target.sync_all()?;
		}
		File::create_new(receipt)?.sync_all()?;
	}
	target.sync_all()?;
	clear(&target, &std::ffi::CString::new(pending)?)?;
	target.sync_all()?;
	Ok(())
}

// Count file contents, including ignored files, without following guest links.
// The two trees share a volume, so statvfs cannot distinguish them.
fn tree_bytes(root: &File, upper: bool) -> Result<u64> {
	let mut bytes = 0u64;
	let mut stack = vec![at::Dir::read_from(root)?];
	while !stack.is_empty() {
		let top = stack.len() == 1;
		let dir = stack.last_mut().unwrap();
		let Some(entry) = dir.next() else {
			stack.pop();
			continue;
		};
		let entry = entry?;
		let name = entry.file_name();
		let parent = dir.fd()?;
		if matches!(name.to_bytes(), b"." | b"..") || upper && top && name.to_bytes() == b"work" {
			continue;
		}
		let st = match at::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
			Err(Errno::NOENT) => continue,
			st => st?,
		};
		match FileType::from_raw_mode(st.st_mode) {
			FileType::Directory => {
				let fd = match at::openat(
					parent,
					name,
					aidash_scratch_archive::DIRECTORY,
					Mode::empty(),
				) {
					Err(Errno::NOENT) => continue,
					fd => fd?,
				};
				stack.push(at::Dir::new(fd)?);
			}
			FileType::RegularFile => bytes = bytes.saturating_add(st.st_size as u64),
			_ => {}
		}
	}
	Ok(bytes)
}

fn usage(root: &File, state: &Path) -> Result<Value> {
	let state = File::open(state)?;
	let root_bytes = match dir(&state, "image-root/upper", false) {
		Ok(upper) => tree_bytes(&upper, true)?,
		Err(e) if errno(&e) == Some(libc::ENOENT) => 0,
		Err(e) => return Err(e),
	};
	Ok(json!(aidash_runner_protocol::task::Usage {
		bytes: tree_bytes(root, false)?,
		root_bytes
	}))
}

fn dispatch(root: &File, root_path: &Path, state: &Path, op: &str, q: &Value) -> Result<Value> {
	match op {
		"usage" => usage(root, state.parent().context("missing volume")?),
		"clear_thread" | "clear-thread" | "wipe_thread" => {
			let id = string(&q["thread_id"])?;
			ensure!(
				uuid::Uuid::parse_str(id).is_ok_and(|u| u.to_string() == id),
				INVALID
			);
			// No patch runs while the files go, and none claimed before runs after.
			let _guard = patch::fence(state, number(&q["clears"])?)?;
			if op == "wipe_thread" {
				wipe_thread(root, state, id, string(&q["ticket"])?)?;
				return Ok(json!({"cleared":true}));
			}
			match dir(root, "threads", false) {
				Ok(d) => clear(&d, &std::ffi::CString::new(id)?)?,
				Err(e) if errno(&e) == Some(libc::ENOENT) => (),
				Err(e) => return Err(e),
			}
			Ok(json!({"cleared":true}))
		}
		"read" => {
			let (d, name) = parent(root, string(&q["path"])?, false)?;
			let mut f = file(&d, name)?;
			let size = f.metadata()?.len();
			let offset = if q["offset"].is_null() {
				0
			} else {
				number(&q["offset"])?.min(size)
			};
			let limit = number(&q["limit"])?;
			ensure!((1..=MB).contains(&limit), "invalid file offset or limit");
			f.seek(SeekFrom::Start(offset))?;
			let mut b = vec![];
			f.take(limit).read_to_end(&mut b)?;
			let next = offset + b.len() as u64;
			Ok(json!({"data":STANDARD.encode(b),"size":size,"next_offset":next,"eof":next>=size}))
		}
		"write" => write(root, state, q),
		"patch" => patch::apply(root, state, q),
		"search" | "manifest" => walk::list(root, root_path, op, q),
		_ => bail!("invalid file operation"),
	}
}
fn errno(e: &anyhow::Error) -> Option<i32> {
	e.downcast_ref::<io::Error>()
		.and_then(io::Error::raw_os_error)
		.or_else(|| e.downcast_ref::<Errno>().map(|e| e.raw_os_error()))
}
fn error(e: anyhow::Error) -> Value {
	let mut message = e.to_string();
	let code = match errno(&e) {
		Some(libc::ENOENT) => {
			message="The named file does not exist. Choose an existing Scratch Space path, for example sample.txt.".into();
			"file_not_found"
		}
		Some(libc::ENOSPC | libc::EDQUOT) => {
			message="The Scratch Space is full. Remove unneeded files or ask its manager to increase its capacity before retrying.".into();
			"scratch_disk_full"
		}
		Some(libc::EACCES) => {
			message="The path is not writable by this command. Choose a path inside the Scratch Space you can write, for example notes/report.txt.".into();
			"invalid_path"
		}
		Some(libc::EROFS) => {
			message="The path is on a read-only filesystem. Choose a path inside the writable Scratch Space, for example notes/report.txt.".into();
			"invalid_path"
		}
		Some(libc::ENAMETOOLONG) => {
			message="A path or name is too long. Use names of at most 255 bytes and a shorter total path.".into();
			"invalid_path"
		}
		Some(libc::EISDIR | libc::ENOTDIR | libc::ELOOP | libc::ENXIO) => {
			message="The path names a directory, a non-directory or a symlink where a plain file was expected. Choose an existing file, for example notes/report.txt.".into();
			"invalid_path"
		}
		Some(libc::EIO | libc::ENOMEM | libc::ENFILE | libc::EMFILE) => "file_io_unavailable",
		Some(_) => "runner_internal_error",
		None if message == INVALID => "invalid_path",
		None if message == UNCERTAIN => "patch_receipt_unavailable",
		None if message == INCOMPLETE => "patch_receipt_incomplete",
		None if message == WIPED => "layer_gone",
		None if message.contains("time budget") => "file_time_limit",
		None if message.starts_with("expected ") => "file_protocol_mismatch",
		None => "invalid_file_request",
	};
	json!({"code":code,"message":message})
}
// The helper handles one request per process. A stuck filesystem read
// must release the Runner lock before its 45-second transport deadline.
extern "C" fn expired(_: i32) {
	let response=br#"{"error":{"code":"file_time_limit","message":"file operation exceeded its 30 s time budget"}}
"#;
	unsafe {
		libc::write(1, response.as_ptr().cast(), response.len());
		libc::_exit(0)
	}
}
pub fn run(op: &str, uid: &str) -> Result<()> {
	pod(uid)?;
	let state = operations::base();
	let bounded = matches!(op, "read" | "search" | "manifest" | "usage");
	if bounded {
		unsafe {
			ensure!(
				libc::signal(libc::SIGALRM, expired as *const () as usize) != libc::SIG_ERR,
				"alarm setup failed"
			);
			libc::alarm(30);
		}
	}
	let result = (|| {
		let work_path = state.join("scratch");
		let root = File::options()
			.read(true)
			.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
			.open(&work_path)?;
		// Patch payloads can exceed 2 MiB on the wire (e.g. JSON-escaped non-ASCII text);
		// align patch admission with the 16 MiB PATCH contract while keeping other ops at 2 MiB.
		let stdin_limit = if op == "patch" { 16 * MB } else { 2 * MB };
		dispatch(
			&root,
			&work_path,
			&state.join("file-writes"),
			op,
			&input(stdin_limit)?,
		)
	})();
	if bounded {
		unsafe {
			libc::alarm(0);
		}
	}
	println!(
		"{}",
		match result {
			Ok(v) => json!({"result":v}),
			Err(e) => json!({"error":error(e)}),
		}
	);
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::os::unix::fs::symlink;
	#[test]
	fn usage_separates_work_from_the_writable_image() -> Result<()> {
		let tmp = tempfile::tempdir()?;
		let root = tmp.path();
		fs::create_dir_all(root.join("scratch/node_modules"))?;
		fs::write(root.join("scratch/node_modules/a"), b"work")?;
		let work_path = root.join("scratch");
		let work = File::open(&work_path)?;
		let query = || {
			dispatch(
				&work,
				&work_path,
				&root.join("file-writes"),
				"usage",
				&json!({}),
			)
		};
		assert_eq!(query()?, json!({"bytes":4,"root_bytes":0}));
		let upper = root.join("image-root/upper");
		fs::create_dir_all(upper.join("usr/bin"))?;
		fs::create_dir_all(upper.join("work"))?;
		fs::write(upper.join("usr/bin/app"), b"package")?;
		fs::write(upper.join("work/a"), b"work")?;
		symlink(root, upper.join("link"))?;
		assert_eq!(query()?, json!({"bytes":4,"root_bytes":7}));
		Ok(())
	}

	#[test]
	fn staged_chunks_and_link_refusal() -> Result<()> {
		let temp = tempfile::tempdir()?;
		let state = temp.path().join("state");
		let root = temp.path().join("scratch");
		mkdir(&root)?;
		let d = File::open(&root)?;
		let dest = root.join("item");
		fs::write(&dest, b"old")?;
		fs::set_permissions(&dest, fs::Permissions::from_mode(0o750))?;
		let mut q = json!({"run_id":"r","path":"item","offset":0,"final":false,"data":"YWJj"});
		assert_eq!(write(&d, &state, &q)?, json!({"size":3}));
		assert_eq!(fs::read(&dest)?, b"old");
		q["final"] = json!(true);
		q["offset"] = json!(1);
		assert!(write(&d, &state, &q).is_err());
		q["offset"] = json!(3);
		write(&d, &state, &q)?;
		assert_eq!(fs::read(&dest)?, b"abcabc");
		assert_eq!(existing(&d, "item")?, Some(0o750));
		symlink(temp.path(), root.join("out"))?;
		for name in ["../item", "/item", "out/item", "out", "a//b", "./item"] {
			q["path"] = json!(name);
			q["offset"] = json!(0);
			assert_eq!(
				error(write(&d, &state, &q).unwrap_err())["code"],
				"invalid_path"
			);
		}
		assert!(!temp.path().join("item").exists());
		Ok(())
	}
	#[test]
	fn manifest_order_differs_from_search_and_resumes_after_delete() -> Result<()> {
		let temp = tempfile::tempdir()?;
		let d = File::open(temp.path())?;
		mkdir(&temp.path().join("a"))?;
		for name in ["a/z", "a.txt", "b", "a/b.log"] {
			fs::write(temp.path().join(name), b"hit\n")?
		}
		let mut q = json!({"include":[],"exclude":["*.log"],"ignore_files":[],"max_files":1});
		let m = walk::list(&d, temp.path(), "manifest", &q)?;
		assert_eq!(m["files"][0]["path"], "a.txt");
		assert_eq!(m["truncated"], true);
		q["after"] = json!("b");
		assert_eq!(
			walk::list(&d, temp.path(), "manifest", &q)?["files"][0]["path"],
			"a/z"
		);
		let mut q = json!({"pattern":"hit","regex":false,"max_results":1});
		let result = walk::list(&d, temp.path(), "search", &q)?;
		assert_eq!(result["matches"][0]["path"], "a/b.log");
		q["after"] = result["next"].clone();
		fs::remove_file(temp.path().join("a/z"))?;
		assert_eq!(
			walk::list(&d, temp.path(), "search", &q)?["matches"][0]["path"],
			"a.txt"
		);
		Ok(())
	}
	#[test]
	fn failed_patch_preserves_previous_files_and_claim() -> Result<()> {
		let temp = tempfile::tempdir()?;
		let d = File::open(temp.path())?;
		let state = temp.path().join("state");
		fs::write(temp.path().join("a"), b"old")?;
		let q = json!({"run_id":"r","claim_id":"00000000-0000-0000-0000-000000000001","apply":true,"patch":"*** Begin Patch\n*** Delete File: a\n*** Update File: missing\n@@\n-old\n+new\n*** End Patch"});
		assert!(patch::apply(&d, &state, &q).is_err());
		assert_eq!(
			error(patch::apply(&d, &state, &q).unwrap_err())["code"],
			"patch_receipt_incomplete"
		);
		assert_eq!(fs::read(temp.path().join("a"))?, b"old");
		Ok(())
	}
	#[test]
	fn a_missing_receipt_and_an_unfinished_one_have_different_codes() -> Result<()> {
		let temp = tempfile::tempdir()?;
		let d = File::open(temp.path())?;
		let state = temp.path().join("state");
		let mut q = json!({"run_id":"r","claim_id":"00000000-0000-0000-0000-000000000002","apply":false,"patch":"*** Begin Patch\n*** Add File: b\n+new\n*** End Patch"});
		assert_eq!(
			error(patch::apply(&d, &state, &q).unwrap_err())["code"],
			"patch_receipt_unavailable"
		);
		// A helper stopped midway leaves the receipt it saved before changing files.
		q["apply"] = json!(true);
		patch::apply(&d, &state, &q)?;
		let receipt = state.join("patch-00000000-0000-0000-0000-000000000002.json");
		let mut saved: Value = serde_json::from_slice(&fs::read(&receipt)?)?;
		saved["result"] = Value::Null;
		fs::write(&receipt, saved.to_string())?;
		assert_eq!(
			error(patch::apply(&d, &state, &q).unwrap_err())["code"],
			"patch_receipt_incomplete"
		);
		Ok(())
	}
	#[test]
	fn a_replayed_wipe_preserves_files_written_after_the_ticket() -> Result<()> {
		let temp = tempfile::tempdir()?;
		let root = File::open(temp.path())?;
		let state = temp.path().join("state");
		let thread = uuid::Uuid::parse_str("00000000-0000-4000-8000-000000000001")?;
		let path = temp.path().join("threads").join(thread.to_string());
		let wipe = |ticket: &str, clears: u64| {
			dispatch(
				&root,
				temp.path(),
				&state,
				"wipe_thread",
				&json!({"thread_id":thread, "ticket":ticket, "clears":clears}),
			)
		};
		fs::create_dir_all(&path)?;
		fs::write(path.join("old"), "old")?;
		wipe("7", 1)?;
		assert!(!path.exists());
		fs::create_dir(&path)?;
		fs::write(path.join("new"), "new")?;
		// The Runner failed to patch the claim, then counted the retry.
		wipe("7", 2)?;
		assert_eq!(fs::read(path.join("new"))?, b"new");
		wipe("8", 3)?;
		assert!(!path.exists());
		Ok(())
	}

	#[test]
	fn a_patch_claimed_before_a_thread_wipe_is_neither_applied_nor_replayed() -> Result<()> {
		let temp = tempfile::tempdir()?;
		let d = File::open(temp.path())?;
		let state = temp.path().join("state");
		let thread = "00000000-0000-0000-0000-0000000000aa";
		let patch = |claim: u8, clears: u64, apply: bool, file: &str| {
			let mut q = json!({"run_id":"r","claim_id":format!("00000000-0000-0000-0000-0000000000{claim:02}"),"apply":apply,"patch":format!("*** Begin Patch\n*** Add File: {file}\n+new\n*** End Patch")});
			// The wire leaves an unwiped volume's count out.
			if clears > 0 {
				q["clears"] = json!(clears);
			}
			patch::apply(&d, &state, &q)
		};
		patch(1, 0, true, "applied")?;
		let wipe = json!({"thread_id":thread,"clears":1});
		dispatch(&d, temp.path(), &state, "clear_thread", &wipe)?;
		for (claim, apply, file) in [
			(1, false, "applied"),
			(1, true, "applied"),
			(2, true, "late"),
		] {
			assert_eq!(
				error(patch(claim, 0, apply, file).unwrap_err())["code"],
				"layer_gone"
			);
		}
		assert!(!temp.path().join("late").exists());
		// A claim counted after the wipe applies once and replays its receipt.
		let first = patch(3, 1, true, "after")?;
		assert_eq!(patch(3, 1, true, "after")?, first);
		// A repeated or delayed wipe never lowers the stored count.
		dispatch(&d, temp.path(), &state, "clear_thread", &wipe)?;
		dispatch(
			&d,
			temp.path(),
			&state,
			"clear_thread",
			&json!({"thread_id":thread,"clears":3}),
		)?;
		dispatch(&d, temp.path(), &state, "clear_thread", &wipe)?;
		assert_eq!(
			error(patch(3, 1, false, "after").unwrap_err())["code"],
			"layer_gone"
		);
		patch(4, 3, true, "later")?;
		// The wipe is counted before it reaches the volume: a claim made in between is
		// applied, its files are then wiped, and its receipt is not replayed.
		patch(5, 4, true, "early")?;
		dispatch(
			&d,
			temp.path(),
			&state,
			"clear_thread",
			&json!({"thread_id":thread,"clears":4}),
		)?;
		for apply in [false, true] {
			assert_eq!(
				error(patch(5, 4, apply, "early").unwrap_err())["code"],
				"layer_gone"
			);
		}
		Ok(())
	}
	#[test]
	fn search_handles_multibyte_utf8_across_read_buffer_boundary() -> Result<()> {
		let temp = tempfile::tempdir()?;
		let d = File::open(temp.path())?;
		// Split both 2-byte ('é') and 3-byte Japanese ('あ') characters across byte 131076.
		let mut content = vec![b'x'; 131075];
		content.extend_from_slice("é\n日本語テスト\n".as_bytes());
		fs::write(temp.path().join("accent.txt"), &content)?;
		let mut jp = vec![b'a'; 131075];
		jp.extend_from_slice("あ\n目標行1\n目標行2\n".as_bytes());
		fs::write(temp.path().join("jp.txt"), &jp)?;
		let first = walk::list(
			&d,
			temp.path(),
			"search",
			&json!({"pattern":"目標行","regex":false,"max_results":1}),
		)?;
		assert_eq!(first["matches"].as_array().unwrap().len(), 1);
		assert_eq!(first["matches"][0]["path"], "jp.txt");
		assert_eq!(first["matches"][0]["text"], "目標行1");
		assert_eq!(first["truncated"], true);
		let second = walk::list(
			&d,
			temp.path(),
			"search",
			&json!({"pattern":"目標行","regex":false,"max_results":1,"after":first["next"]}),
		)?;
		assert_eq!(second["matches"].as_array().unwrap().len(), 1);
		assert_eq!(second["matches"][0]["text"], "目標行2");
		assert_eq!(second["truncated"], false);
		let accent = walk::list(
			&d,
			temp.path(),
			"search",
			&json!({"pattern":"日本語","regex":false,"max_results":5}),
		)?;
		assert_eq!(accent["matches"][0]["path"], "accent.txt");
		Ok(())
	}
}
