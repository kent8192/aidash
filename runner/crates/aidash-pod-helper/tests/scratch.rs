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

#[test]
fn staged_acp_skills_are_excluded_from_fingerprint_and_archives_while_user_skills_stay() {
	let tmp = tempfile::tempdir().unwrap();
	let root = tmp.path().join("work");
	let staged_dir = tmp.path().join("acp-staged");
	fs::create_dir_all(&staged_dir).unwrap();
	fs::create_dir_all(root.join(".claude/skills/user-skill")).unwrap();
	fs::write(root.join(".claude/skills/user-skill/SKILL.md"), b"user").unwrap();
	fs::write(root.join("app.txt"), b"hello").unwrap();

	let run_with_staged = |op: &str, args: &[&str]| {
		let mut child = Command::new(env!("CARGO_BIN_EXE_aidash-pod-helper"))
			.env("AIDASH_ACP_STAGED_DIR", &staged_dir)
			.arg(op)
			.arg(root.canonicalize().unwrap())
			.args(args)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.spawn()
			.unwrap();
		child.stdin.take().unwrap().write_all(&[]).unwrap();
		success(child.wait_with_output().unwrap())
	};

	let baseline_fp: ScratchFingerprint =
		serde_json::from_slice(&run_with_staged("scratch-fingerprint", &["1024"])).unwrap();

	// Stage Aidash Skills into `.claude/skills` (existing dir) and `.agents/skills` (newly created).
	let owner = "owner-integration-1";
	let claude_staged = root.join(".claude/skills/shared-task-coordination");
	let agents_staged = root.join(".agents/skills/shared-task-coordination");
	fs::create_dir_all(&claude_staged).unwrap();
	fs::write(claude_staged.join(".aidash-staged"), owner).unwrap();
	fs::write(
		claude_staged.join("SKILL.md"),
		b"built-in-skill-body-that-must-not-enter-checkpoints",
	)
	.unwrap();
	fs::create_dir_all(&agents_staged).unwrap();
	fs::write(agents_staged.join(".aidash-staged"), owner).unwrap();
	fs::write(
		agents_staged.join("SKILL.md"),
		b"built-in-skill-body-that-must-not-enter-checkpoints",
	)
	.unwrap();
	#[cfg(unix)]
	let (claude_dev, claude_ino, agents_dev, agents_ino) = {
		use std::os::unix::fs::MetadataExt;
		let cm = fs::symlink_metadata(&claude_staged).unwrap();
		let am = fs::symlink_metadata(&agents_staged).unwrap();
		(cm.dev(), cm.ino(), am.dev(), am.ino())
	};
	fs::write(
		staged_dir.join("op-1.json"),
		json!({
			"owner": owner,
			"skills": [
				{
					"path": ".claude/skills/shared-task-coordination",
					"dev": claude_dev,
					"ino": claude_ino
				},
				{
					"path": ".agents/skills/shared-task-coordination",
					"dev": agents_dev,
					"ino": agents_ino
				}
			],
			"created_dirs": [".agents", ".agents/skills"]
		})
		.to_string(),
	)
	.unwrap();

	// Fingerprint and byte count match the clean baseline identically.
	let during_fp: ScratchFingerprint =
		serde_json::from_slice(&run_with_staged("scratch-fingerprint", &["1024"])).unwrap();
	assert_eq!(during_fp.digest, baseline_fp.digest);
	assert_eq!(during_fp.bytes, baseline_fp.bytes);
	assert!(during_fp.excluded.is_empty());

	// Both filtered and unfiltered archives exclude staged Skills while keeping the user Skill.
	for flags in [&["1024"][..], &["1024", "--unfiltered"][..]] {
		let raw = run_with_staged("scratch-archive", flags);
		let mut frame = raw.splitn(2, |b| *b == b'\n');
		let facts: ScratchArchiveFacts = serde_json::from_slice(frame.next().unwrap()).unwrap();
		let gzip = frame.next().unwrap();
		assert_eq!(facts.bytes, baseline_fp.bytes);
		let restored = tmp.path().join(format!("restored-{}", flags.len()));
		fs::create_dir_all(&restored).unwrap();
		success(run("scratch-restore", &restored, &["1024"], gzip));
		assert_eq!(
			fs::read(restored.join(".claude/skills/user-skill/SKILL.md")).unwrap(),
			b"user"
		);
		assert_eq!(fs::read(restored.join("app.txt")).unwrap(), b"hello");
		assert!(
			!restored
				.join(".claude/skills/shared-task-coordination")
				.exists()
		);
		assert!(!restored.join(".agents").exists());
	}

	// M-R2-03: If a staged skill cannot be removed (e.g. read-only parent), its exclusion
	// manifest stays in `staged_dir` so subsequent `scratch-fingerprint` / `scratch-archive`
	// calls still exclude the unremoved skill rather than capturing it into checkpoints.
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		let claude_skills = root.join(".claude/skills");
		fs::set_permissions(&claude_skills, fs::Permissions::from_mode(0o555)).unwrap();
		// Even while the staged skill stays on disk, byte count excludes it and archive omits it.
		let fp_while_locked: ScratchFingerprint =
			serde_json::from_slice(&run_with_staged("scratch-fingerprint", &["1024"])).unwrap();
		assert_eq!(fp_while_locked.bytes, baseline_fp.bytes);
		let raw = run_with_staged("scratch-archive", &["1024", "--unfiltered"]);
		let mut frame = raw.splitn(2, |b| *b == b'\n');
		let facts: ScratchArchiveFacts = serde_json::from_slice(frame.next().unwrap()).unwrap();
		let gzip = frame.next().unwrap();
		assert_eq!(facts.bytes, baseline_fp.bytes);
		let restored_locked = tmp.path().join("restored-locked");
		fs::create_dir_all(&restored_locked).unwrap();
		success(run("scratch-restore", &restored_locked, &["1024"], gzip));
		assert!(
			!restored_locked
				.join(".claude/skills/shared-task-coordination")
				.exists()
		);
		assert_eq!(
			fs::read(restored_locked.join(".claude/skills/user-skill/SKILL.md")).unwrap(),
			b"user"
		);
		fs::set_permissions(&claude_skills, fs::Permissions::from_mode(0o755)).unwrap();
	}

	// H-R3-03: If the user replaces the staged Skill directory with their own directory of the
	// same name (no `.aidash-staged`), checkpoints MUST include the user's replacement rather
	// than hiding it behind the stale manifest entry.
	fs::remove_dir_all(&claude_staged).unwrap();
	fs::create_dir(&claude_staged).unwrap();
	fs::write(claude_staged.join("SKILL.md"), b"user-replaced").unwrap();
	let raw_replaced = run_with_staged("scratch-archive", &["1024"]);
	let mut frame = raw_replaced.splitn(2, |b| *b == b'\n');
	let _facts: ScratchArchiveFacts = serde_json::from_slice(frame.next().unwrap()).unwrap();
	let gzip_replaced = frame.next().unwrap();
	let restored_replaced = tmp.path().join("restored-replaced");
	fs::create_dir_all(&restored_replaced).unwrap();
	success(run(
		"scratch-restore",
		&restored_replaced,
		&["1024"],
		gzip_replaced,
	));
	assert_eq!(
		fs::read(restored_replaced.join(".claude/skills/shared-task-coordination/SKILL.md"))
			.unwrap(),
		b"user-replaced"
	);

	// M-R3-02: A corrupt JSON manifest in `staged_dir` MUST fail closed for both
	// `scratch-fingerprint` and `scratch-archive` (filtered & unfiltered) instead of being
	// treated as an empty manifest.
	fs::write(staged_dir.join("corrupt.json"), b"{not-valid-json").unwrap();
	for (op, flags) in [
		("scratch-fingerprint", &["1024"][..]),
		("scratch-archive", &["1024"][..]),
		("scratch-archive", &["1024", "--unfiltered"][..]),
	] {
		let out = Command::new(env!("CARGO_BIN_EXE_aidash-pod-helper"))
			.arg(op)
			.arg(&root)
			.args(flags)
			.env("AIDASH_ACP_STAGED_DIR", &staged_dir)
			.stdin(Stdio::null())
			.output()
			.unwrap();
		assert!(
			!out.status.success(),
			"{op} {flags:?} must fail closed on corrupt staged manifest"
		);
	}
	assert!(
		staged_dir.join("corrupt.json").exists(),
		"corrupt manifest must not be deleted on failure"
	);
	fs::remove_file(staged_dir.join("corrupt.json")).unwrap();

	// M-R4-03: A tombstone left behind by SIGKILL right after rename is still excluded from
	// `scratch-fingerprint` and `scratch-archive` because it was persisted in the manifest
	// BEFORE rename and still carries `.aidash-staged` + `(dev, ino)`.
	let tomb = root.join(".agents/skills/.aidash-removing-tomb1-skill");
	fs::create_dir_all(&tomb).unwrap();
	fs::write(tomb.join(".aidash-staged"), "owner-tomb-1").unwrap();
	fs::write(tomb.join("SKILL.md"), b"tombstone-must-not-leak").unwrap();
	#[cfg(unix)]
	let (t_dev, t_ino) = {
		use std::os::unix::fs::MetadataExt;
		let m = fs::symlink_metadata(&tomb).unwrap();
		(m.dev(), m.ino())
	};
	fs::write(
		staged_dir.join("op-tomb.json"),
		json!({
			"owner": "owner-tomb-1",
			"skills": [{
				"path": ".agents/skills/.aidash-removing-tomb1-skill",
				"dev": t_dev,
				"ino": t_ino
			}],
			"created_dirs": [".agents", ".agents/skills"]
		})
		.to_string(),
	)
	.unwrap();
	let raw_tomb = run_with_staged("scratch-archive", &["1024", "--unfiltered"]);
	let mut frame = raw_tomb.splitn(2, |b| *b == b'\n');
	let _facts: ScratchArchiveFacts = serde_json::from_slice(frame.next().unwrap()).unwrap();
	let gzip_tomb = frame.next().unwrap();
	let restored_tomb = tmp.path().join("restored-tomb");
	fs::create_dir_all(&restored_tomb).unwrap();
	success(run("scratch-restore", &restored_tomb, &["1024"], gzip_tomb));
	assert!(
		!restored_tomb
			.join(".agents/skills/.aidash-removing-tomb1-skill")
			.exists(),
		"crashed tombstone recorded in manifest must be excluded from checkpoints"
	);
}

/// M-R5-02, M-R5-07 & L-R5-01 end-to-end helper binary check:
/// - Displaced user directory awaiting restore is NOT hidden from archives.
/// - FIFO at `.aidash-staged` never blocks `scratch-fingerprint` / `scratch-archive`.
/// - `removing_empty: true` empty tombstone IS excluded from archives while non-empty ones are not.
#[test]
fn round5_fifo_displaced_and_empty_tombstone_exclusions() {
	let tmp = tempfile::tempdir().unwrap();
	let root = tmp.path().join("work");
	let staged_dir = tmp.path().join("acp-staged");
	fs::create_dir_all(&staged_dir).unwrap();

	let displaced = root.join(".claude/skills/.aidash-removing-disp-1111111111111111");
	fs::create_dir_all(&displaced).unwrap();
	fs::write(displaced.join("SKILL.md"), b"displaced-user-data").unwrap();

	let empty_tomb = root.join(".claude/skills/.aidash-removing-emp-2222222222222222");
	fs::create_dir_all(&empty_tomb).unwrap();

	let nonempty_tomb = root.join(".claude/skills/.aidash-removing-non-3333333333333333");
	fs::create_dir_all(&nonempty_tomb).unwrap();
	fs::write(nonempty_tomb.join("user.txt"), b"must-stay").unwrap();

	let fifo_dir = root.join(".claude/skills/fifo-user");
	fs::create_dir_all(&fifo_dir).unwrap();
	fs::write(fifo_dir.join("SKILL.md"), b"fifo-sibling").unwrap();
	let fifo_path = fifo_dir.join(".aidash-staged");
	assert!(
		Command::new("mkfifo")
			.arg(&fifo_path)
			.status()
			.unwrap()
			.success()
	);

	use std::os::unix::fs::MetadataExt;
	let emp_m = fs::symlink_metadata(&empty_tomb).unwrap();
	let non_m = fs::symlink_metadata(&nonempty_tomb).unwrap();
	let fifo_m = fs::symlink_metadata(&fifo_dir).unwrap();
	fs::write(
		staged_dir.join("op-r5.json"),
		json!({
			"owner": "owner-r5",
			"skills": [
				{
					"path": ".claude/skills/.aidash-removing-disp-1111111111111111",
					"dev": null,
					"ino": null,
					"origin": ".claude/skills/user-skill"
				},
				{
					"path": ".claude/skills/.aidash-removing-emp-2222222222222222",
					"dev": emp_m.dev(),
					"ino": emp_m.ino(),
					"removing_empty": true
				},
				{
					"path": ".claude/skills/.aidash-removing-non-3333333333333333",
					"dev": non_m.dev(),
					"ino": non_m.ino(),
					"removing_empty": true
				},
				{
					"path": ".claude/skills/fifo-user",
					"dev": fifo_m.dev(),
					"ino": fifo_m.ino()
				}
			],
			"created_dirs": [".claude", ".claude/skills"]
		})
		.to_string(),
	)
	.unwrap();

	// Must NOT hang on FIFO marker! (Also fails with UnsupportedFile because the FIFO itself
	// sits in `/work`, proving `load_staged_exclusions` returned immediately without blocking
	// AND refused to exclude the user directory containing the FIFO.)
	let fp_out = Command::new(env!("CARGO_BIN_EXE_aidash-pod-helper"))
		.env("AIDASH_ACP_STAGED_DIR", &staged_dir)
		.arg("scratch-fingerprint")
		.arg(root.canonicalize().unwrap())
		.arg("4096")
		.stdin(Stdio::null())
		.output()
		.unwrap();
	assert_eq!(
		refused(fp_out),
		Detail::UnsupportedFile {
			path: ".claude/skills/fifo-user/.aidash-staged".into()
		}
	);
	fs::remove_file(&fifo_path).unwrap();

	// Now archive cleanly and verify: empty_tomb excluded, displaced + nonempty_tomb + fifo_dir kept.
	let arch_out = Command::new(env!("CARGO_BIN_EXE_aidash-pod-helper"))
		.env("AIDASH_ACP_STAGED_DIR", &staged_dir)
		.arg("scratch-archive")
		.arg(root.canonicalize().unwrap())
		.args(["4096", "--unfiltered"])
		.stdin(Stdio::null())
		.output()
		.unwrap();
	let raw = success(arch_out);
	let mut frame = raw.splitn(2, |b| *b == b'\n');
	let _facts: ScratchArchiveFacts = serde_json::from_slice(frame.next().unwrap()).unwrap();
	let gzip = frame.next().unwrap();
	let restored = tmp.path().join("restored");
	fs::create_dir_all(&restored).unwrap();
	success(run("scratch-restore", &restored, &["4096"], gzip));
	assert!(
		!restored
			.join(".claude/skills/.aidash-removing-emp-2222222222222222")
			.exists(),
		"owned empty tombstone must be excluded from archives"
	);
	assert_eq!(
		fs::read(restored.join(".claude/skills/.aidash-removing-disp-1111111111111111/SKILL.md"))
			.unwrap(),
		b"displaced-user-data",
		"displaced user directory must never be hidden from archives"
	);
	assert_eq!(
		fs::read(restored.join(".claude/skills/.aidash-removing-non-3333333333333333/user.txt"))
			.unwrap(),
		b"must-stay",
		"non-empty tombstone must never be hidden from archives"
	);
}

#[test]
fn delegated_stage_root_manifest_excludes_staged_skills_from_fingerprint() {
	let tmp = tempfile::tempdir().unwrap();
	let root = tmp.path().join("work");
	let staged_dir = tmp.path().join("acp-staged");
	let stage_root = tmp.path().join("acp-stage");
	let manifests = stage_root.join("manifests");
	fs::create_dir_all(&staged_dir).unwrap();
	fs::create_dir_all(&manifests).unwrap();
	fs::create_dir_all(&root).unwrap();
	fs::write(root.join("app.txt"), b"hello").unwrap();

	let fp = || -> ScratchFingerprint {
		let out = Command::new(env!("CARGO_BIN_EXE_aidash-pod-helper"))
			.env("AIDASH_ACP_STAGED_DIR", &staged_dir)
			.env("AIDASH_ACP_STAGE_ROOT", &stage_root)
			.arg("scratch-fingerprint")
			.arg(root.canonicalize().unwrap())
			.arg("4096")
			.stdin(Stdio::null())
			.output()
			.unwrap();
		serde_json::from_slice(&success(out)).unwrap()
	};

	let baseline = fp();
	let owner = "delegated-owner-1";
	let skill_dir = root.join(".agents/skills/delegated-demo");
	fs::create_dir_all(&skill_dir).unwrap();
	fs::write(skill_dir.join(".aidash-staged"), owner).unwrap();
	fs::write(skill_dir.join("SKILL.md"), b"delegated-skill-body").unwrap();
	#[cfg(unix)]
	let (dev, ino) = {
		use std::os::unix::fs::MetadataExt;
		let meta = fs::symlink_metadata(&skill_dir).unwrap();
		(meta.dev(), meta.ino())
	};
	#[cfg(not(unix))]
	let (dev, ino) = (0u64, 0u64);

	fs::write(
		manifests.join("op-delegated.json"),
		serde_json::json!({
			"owner": owner,
			"skills": [{"path": ".agents/skills/delegated-demo", "dev": dev, "ino": ino}],
			"created_dirs": [".agents/skills", ".agents"],
		})
		.to_string(),
	)
	.unwrap();

	let with_delegated_skill = fp();
	assert_eq!(with_delegated_skill.digest, baseline.digest);
	assert_eq!(with_delegated_skill.bytes, baseline.bytes);
}
