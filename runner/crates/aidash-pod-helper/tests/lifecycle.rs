use serde_json::{Value, json};
use std::{
	collections::{BTreeMap, HashMap},
	fs::{self, File},
	io::Write,
	os::unix::fs::{MetadataExt, symlink},
	path::Path,
	process::{Command, Stdio},
	time::{Duration, Instant},
};
use tar::EntryType;
const BIN: &str = env!("CARGO_BIN_EXE_aidash-pod-helper");
fn run(args: &[&str]) -> Vec<u8> {
	let o = Command::new(BIN).args(args).output().unwrap();
	assert!(
		o.status.success(),
		"{args:?}: {}",
		String::from_utf8_lossy(&o.stderr)
	);
	o.stdout
}
fn path(p: &Path) -> &str {
	p.to_str().unwrap()
}
/// Archive the volume to `file` and return each member's type and PAX records by name.
fn archive(volume: &Path, file: &Path) -> BTreeMap<String, (EntryType, HashMap<String, String>)> {
	fs::write(file, run(&["checkpoint", "archive", path(volume)])).unwrap();
	tar::Archive::new(File::open(file).unwrap())
		.entries()
		.unwrap()
		.map(|entry| {
			let mut entry = entry.unwrap();
			let records = entry
				.pax_extensions()
				.unwrap()
				.unwrap()
				.map(|record| {
					let record = record.unwrap();
					(record.key().unwrap().into(), record.value().unwrap().into())
				})
				.collect();
			let name = path(&entry.path().unwrap()).to_owned();
			(name, (entry.header().entry_type(), records))
		})
		.collect()
}
#[test]
fn prepare_handshake_and_symlink_refusal() {
	let d = tempfile::tempdir().unwrap();
	let root = d.path().canonicalize().unwrap();
	let h = root.join("helpers");
	let v = root.join("volume");
	for p in [&h, &v] {
		fs::create_dir(p).unwrap()
	}
	// The mounted volume can be another one that already holds files.
	let kept = v.join("operation-output/result");
	fs::create_dir(kept.parent().unwrap()).unwrap();
	fs::write(&kept, "saved").unwrap();
	let args = ["prepare", path(&h), path(&v), "5"];
	let mut child = Command::new(BIN).args(args).spawn().unwrap();
	let start = Instant::now();
	while !h.join(".guard-waiting").is_file() {
		assert!(start.elapsed() < Duration::from_secs(5));
		std::thread::sleep(Duration::from_millis(10))
	}
	assert!(child.try_wait().unwrap().is_none());
	// Nothing on the volume changes before the gate opens.
	let names: Vec<_> = fs::read_dir(&v)
		.unwrap()
		.map(|entry| entry.unwrap().file_name())
		.collect();
	assert_eq!(names, ["operation-output"]);
	assert_eq!(fs::read(&kept).unwrap(), b"saved");
	fs::write(h.join(".guard-ready"), "100").unwrap();
	assert!(child.wait().unwrap().success());
	let bin = h.join("aidash-pod-helper");
	assert_eq!(fs::metadata(&bin).unwrap().mode() & 0o777, 0o755);
	assert_eq!(fs::read(bin).unwrap(), fs::read(BIN).unwrap());
	assert_eq!(
		fs::metadata(v.join(".space-reserve")).unwrap().len(),
		16 << 20
	);
	assert!(v.join("scratch").is_dir() && v.join("image-root").is_dir());
	let manifest: Value =
		serde_json::from_slice(&fs::read(h.join("manifest.json")).unwrap()).unwrap();
	assert_eq!(
		manifest,
		serde_json::from_slice::<Value>(&run(&["manifest"])).unwrap()
	);
	assert_eq!(run(&["manifest"]), run(&["--capabilities"]));
	assert!(run(&["--version"]).starts_with(b"aidash-pod-helper "));
	fs::remove_file(h.join(".guard-ready")).unwrap();
	symlink("manifest.json", h.join(".guard-ready")).unwrap();
	assert!(!Command::new(BIN).args(args).status().unwrap().success());
	fs::remove_file(h.join(".guard-ready")).unwrap();
	fs::write(h.join(".guard-ready"), "100").unwrap();
	fs::remove_dir(v.join("image-root")).unwrap();
	symlink(&h, v.join("image-root")).unwrap();
	assert!(!Command::new(BIN).args(args).status().unwrap().success());
}
fn prune(root: &Path) -> bool {
	let mut child = Command::new(BIN)
		.args(["checkpoint", "prune", path(root)])
		.stdin(Stdio::piped())
		.spawn()
		.unwrap();
	child.stdin.take().unwrap().write_all(json!({"a":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","b":"stale"}).to_string().as_bytes()).unwrap();
	child.wait().unwrap().success()
}
#[test]
fn snapshot_and_exclusive_prune() {
	let d = tempfile::tempdir().unwrap();
	let root = d.path().canonicalize().unwrap();
	let work = root.join("upper/work");
	fs::create_dir_all(work.join("target")).unwrap();
	fs::write(work.join("a"), b"abc").unwrap();
	fs::hard_link(work.join("a"), work.join("b")).unwrap();
	symlink("a", work.join("link")).unwrap();
	xattr::set(work.join("a"), "user.test", b"value").unwrap();
	xattr::set(&work, "user.overlay.opaque", b"y").unwrap();
	let file = root.join("snapshot.tar");
	let members = archive(&root, &file);
	assert_eq!(
		members["./work"].1["AIDASH.xattr.user.overlay.opaque"],
		"eQ=="
	);
	assert_eq!(members["./work/a"].0, EntryType::Regular);
	let (kind, link) = &members["./work/b"];
	assert_eq!(*kind, EntryType::Link);
	assert_eq!(link["linkpath"], "./work/a");
	assert_eq!(link["AIDASH.file_size"], "3");
	// Every name tells all about its file, whichever one a reader starts with.
	assert_eq!(link["AIDASH.xattr.user.test"], "dmFsdWU=");
	let offset = link["AIDASH.file_offset"].parse::<usize>().unwrap();
	assert_eq!(&fs::read(&file).unwrap()[offset..offset + 3], b"abc");
	fs::write(work.join("a"), "changed").unwrap();
	run(&["checkpoint", "restore", path(&root), path(&file)]);
	assert_eq!(fs::read(work.join("link")).unwrap(), b"abc");
	assert_eq!(
		work.join("a").metadata().unwrap().ino(),
		work.join("b").metadata().unwrap().ino()
	);
	assert_eq!(
		xattr::get(work.join("a"), "user.test").unwrap().unwrap(),
		b"value"
	);
	let lock = File::open(&root).unwrap();
	lock.lock_shared().unwrap();
	assert!(!prune(&root));
	assert!(work.join("target").exists());
	drop(lock);
	assert!(prune(&root));
	assert!(!work.join("target").exists());
	assert!(!work.join("a").exists());
	assert!(work.join("b").exists())
}

#[test]
fn truncated_snapshot_cannot_replace_upper() {
	let temp = tempfile::tempdir().unwrap();
	let root = temp.path().canonicalize().unwrap();
	fs::create_dir(root.join("upper")).unwrap();
	let keep = root.join("upper/keep");
	fs::write(&keep, "preserved").unwrap();
	let file = root.join("broken.tar");
	fs::write(&file, [0; 512]).unwrap();
	assert!(
		!Command::new(BIN)
			.args(["checkpoint", "restore", path(&root), path(&file)])
			.status()
			.unwrap()
			.success()
	);
	assert_eq!(fs::read_to_string(keep).unwrap(), "preserved");
}

#[test]
fn restore_preserves_nested_tree_metadata_and_pre_epoch_fractional_mtimes() {
	let temp = tempfile::tempdir().unwrap();
	let root = temp.path().canonicalize().unwrap();
	let nested = root.join("upper/work/a/b/c");
	fs::create_dir_all(&nested).unwrap();
	let neg = nested.join("pre_epoch");
	let pos = nested.join("post_epoch");
	fs::write(&neg, b"neg-data").unwrap();
	fs::write(&pos, b"pos-data").unwrap();
	fs::hard_link(&neg, nested.join("pre_epoch_link")).unwrap();
	xattr::set(&neg, "user.meta", b"ok").unwrap();
	let neg_ts = filetime::FileTime::from_unix_time(-1, 500_000_000);
	let pos_ts = filetime::FileTime::from_unix_time(1_700_000_000, 250_000_000);
	filetime::set_file_times(&neg, neg_ts, neg_ts).unwrap();
	filetime::set_file_times(&pos, pos_ts, pos_ts).unwrap();

	let file = root.join("nested.tar");
	let members = archive(&root, &file);
	assert_eq!(members["./work/a/b/c/pre_epoch"].1["mtime"], "-0.500000000");
	assert_eq!(
		members["./work/a/b/c/post_epoch"].1["mtime"],
		"1700000000.250000000"
	);

	// Replace upper with a distinct prior tree, then atomically restore.
	fs::remove_dir_all(root.join("upper")).unwrap();
	fs::create_dir_all(root.join("upper/work")).unwrap();
	fs::write(root.join("upper/work/old"), b"prior").unwrap();
	run(&["checkpoint", "restore", path(&root), path(&file)]);
	assert!(!root.join("upper/work/old").exists());
	assert_eq!(fs::read(&neg).unwrap(), b"neg-data");
	assert_eq!(
		neg.metadata().unwrap().ino(),
		nested.join("pre_epoch_link").metadata().unwrap().ino()
	);
	assert_eq!(xattr::get(&neg, "user.meta").unwrap().unwrap(), b"ok");
	let restored_neg = neg.metadata().unwrap();
	assert_eq!(
		(restored_neg.mtime(), restored_neg.mtime_nsec()),
		(-1, 500_000_000)
	);
	let restored_pos = pos.metadata().unwrap();
	assert_eq!(
		(restored_pos.mtime(), restored_pos.mtime_nsec()),
		(1_700_000_000, 250_000_000)
	);
}
