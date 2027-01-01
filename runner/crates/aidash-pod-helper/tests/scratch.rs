//! The helper process is the wire boundary, including stderr and exit status.
use aidash_runner_protocol::task::{
	PackageInventoryResponse, ScratchArchiveErrorDetail as Detail, ScratchArchiveFacts,
	ScratchArchiveWritten, ScratchFingerprint,
};
use aidash_scratch_archive::{Options, verify};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
	fs,
	io::Write,
	os::unix::fs::{PermissionsExt, symlink},
	path::Path,
	process::{Command, Output, Stdio},
};

fn run(op: &str, root: &Path, args: &[&str], input: &[u8]) -> Output {
	let mut child = Command::new(env!("CARGO_BIN_EXE_aidash-pod-helper"))
		.arg(op)
		.arg(root.canonicalize().unwrap())
		.args(args)
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.unwrap();
	child.stdin.take().unwrap().write_all(input).unwrap();
	child.wait_with_output().unwrap()
}

fn success(output: Output) -> Vec<u8> {
	assert!(
		output.status.success(),
		"{}",
		String::from_utf8_lossy(&output.stderr)
	);
	output.stdout
}

fn refused(output: Output) -> Detail {
	assert!(!output.status.success());
	assert!(output.stdout.is_empty());
	serde_json::from_slice(&output.stderr).unwrap()
}

#[test]
fn survey_and_restore_preserve_the_work_tree_without_the_overlay() {
	let tmp = tempfile::tempdir().unwrap();
	let root = tmp.path().join("work");
	fs::create_dir_all(root.join(".git")).unwrap();
	fs::create_dir(root.join("node_modules")).unwrap();
	fs::write(root.join("node_modules/cache"), b"missing").unwrap();
	fs::write(root.join(".git/HEAD"), b"head").unwrap();
	fs::write(root.join("run"), b"app").unwrap();
	fs::set_permissions(root.join("run"), fs::Permissions::from_mode(0o751)).unwrap();
	symlink("run", root.join("link")).unwrap();
	let survey = || {
		let bytes = success(run("scratch-fingerprint", &root, &["7"], &[]));
		serde_json::from_slice::<ScratchFingerprint>(&bytes).unwrap()
	};
	let fp = survey();
	assert_eq!(fp.bytes, 7);
	assert!(fp.newest_change_unix.is_some());
	assert_eq!(fp.excluded, ["node_modules/"]);
	#[cfg(not(target_os = "linux"))]
	assert_eq!(fp.open_writers, None);
	#[cfg(target_os = "linux")]
	if unsafe { libc::geteuid() } == 0 {
		assert_eq!(fp.open_writers, Some(0));
		let writer = fs::OpenOptions::new()
			.append(true)
			.open(root.join("run"))
			.unwrap();
		assert_eq!(survey().open_writers, Some(1));
		drop(writer);
		assert_eq!(survey().open_writers, Some(0));
	}
	let archive = success(run("scratch-archive", &root, &["7"], &[]));
	let mut frame = archive.splitn(2, |b| *b == b'\n');
	let line = frame.next().unwrap();
	let facts: ScratchArchiveFacts = serde_json::from_slice(line).unwrap();
	let gzip = frame.next().unwrap();
	assert_eq!(facts.fingerprint, fp.digest);
	assert_eq!(facts.bytes, 7);
	assert_eq!(facts.excluded, fp.excluded);
	assert_eq!(facts.sha256, verify(gzip, &Options::work(7)).unwrap());
	assert_eq!(
		serde_json::from_slice::<serde_json::Value>(line).unwrap()["gzip_sha256"],
		format!("{:x}", Sha256::digest(gzip))
	);
	let overlay = tmp.path().join("image-root/upper");
	fs::create_dir_all(&overlay).unwrap();
	fs::write(overlay.join("kept"), b"os").unwrap();
	fs::remove_dir_all(root.join(".git")).unwrap();
	symlink(&overlay, root.join(".git")).unwrap();
	fs::write(root.join("old"), b"old").unwrap();
	refused(run("scratch-restore", &root, &["7"], gzip));
	for (quota, data) in [("6", gzip), ("7", &gzip[..gzip.len() - 1])] {
		refused(run("scratch-restore", &root, &[quota, "--replace"], data));
		assert!(root.join("old").exists());
	}
	let restored = success(run("scratch-restore", &root, &["7", "--replace"], gzip));
	let written: ScratchArchiveWritten = serde_json::from_slice(&restored).unwrap();
	assert_eq!((written.bytes, written.sha256), (7, facts.sha256));
	assert_eq!(fs::read(root.join(".git/HEAD")).unwrap(), b"head");
	assert_eq!(fs::read_link(root.join("link")).unwrap(), Path::new("run"));
	assert_eq!(
		fs::metadata(root.join("run")).unwrap().permissions().mode() & 0o777,
		0o751
	);
	assert!(!root.join("old").exists());
	assert!(!root.join("node_modules").exists());
	assert_eq!(fs::read(overlay.join("kept")).unwrap(), b"os");
	assert!(!overlay.join("HEAD").exists());
}

#[test]
fn rejected_captures_only_emit_typed_stderr() {
	let tmp = tempfile::tempdir().unwrap();
	let root = tmp.path();
	fs::write(root.join("file"), b"four").unwrap();
	assert_eq!(
		refused(run("scratch-archive", root, &["3"], &[])),
		Detail::QuotaExceeded {
			bytes: 4,
			limit: 3,
			largest: vec![("file".into(), 4)],
		}
	);
	fs::write(root.join(".archiveignore"), b"ok\n[bad\n").unwrap();
	for op in ["scratch-archive", "scratch-fingerprint"] {
		assert_eq!(
			refused(run(op, root, &["100"], &[])),
			Detail::InvalidRules { line: Some(2) }
		);
	}
}

#[test]
fn package_sources_follow_installed_versions() {
	let tmp = tempfile::tempdir().unwrap();
	let root = tmp.path();
	for (path, data) in [
		(
			"var/lib/dpkg/status",
			"Package: app\nStatus: install ok installed\nVersion: 2\n",
		),
		(
			"var/lib/apt/lists/stale_dists_a_main_Packages",
			"Package: app\nVersion: 1\n",
		),
		(
			"var/lib/apt/lists/test.org_debian_dists_sid_main_binary-arm64_Packages",
			"Package: app\nVersion: 2\n",
		),
		("lib/apk/db/installed", "P:tool\nV:3\n"),
		(
			"etc/apk/repositories",
			"https://account@test.org/packages?secret",
		),
	] {
		let path = root.join(path);
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		fs::write(path, data).unwrap();
	}
	let bytes = success(run("packages", root, &[], &[]));
	let inventory: PackageInventoryResponse = serde_json::from_slice(&bytes).unwrap();
	assert_eq!(
		json!(inventory),
		json!({"complete":true,"present_managers":["dpkg","apk"],"packages":[
			{"manager":"dpkg","name":"app","version":"2","source":"test.org/debian sid/main"},
			{"manager":"apk","name":"tool","version":"3","source":"https://test.org/packages"},
		]})
	);
}

#[test]
fn archive_flags_support_unfiltered_and_expected_fingerprint() {
	let tmp = tempfile::tempdir().unwrap();
	let root = tmp.path().join("work");
	fs::create_dir_all(root.join("node_modules")).unwrap();
	fs::write(root.join("node_modules/lib.js"), b"module").unwrap();
	fs::write(root.join(".archiveignore"), b"[broken\n").unwrap();

	let raw = success(run(
		"scratch-archive",
		&root,
		&["1024", "--unfiltered"],
		&[],
	));
	let mut frame = raw.splitn(2, |b| *b == b'\n');
	let facts: ScratchArchiveFacts = serde_json::from_slice(frame.next().unwrap()).unwrap();
	let gzip = frame.next().unwrap();
	assert!(facts.excluded.is_empty());

	// Restoring an unfiltered archive containing a broken `.archiveignore` succeeds cleanly.
	let restored_root = tmp.path().join("restored");
	fs::create_dir_all(&restored_root).unwrap();
	let restored = success(run("scratch-restore", &restored_root, &["1024"], gzip));
	let written: ScratchArchiveWritten = serde_json::from_slice(&restored).unwrap();
	assert_eq!(written.sha256, facts.sha256);
	assert_eq!(
		fs::read(restored_root.join("node_modules/lib.js")).unwrap(),
		b"module"
	);

	// Wrong expected fingerprint fails with Unstable.
	fs::remove_file(root.join(".archiveignore")).unwrap();
	let wrong = "0".repeat(64);
	assert_eq!(
		refused(run(
			"scratch-archive",
			&root,
			&["1024", "--expected-fingerprint", &wrong],
			&[]
		)),
		Detail::Unstable
	);
}
