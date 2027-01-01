use super::*;
use flate2::{Compression, write::GzEncoder};
use std::{
	fs::{self, OpenOptions, Permissions},
	io::Write,
	os::unix::{
		fs::{PermissionsExt, symlink},
		net::UnixListener,
	},
	time::{Duration, UNIX_EPOCH},
};
use tar::{Builder, EntryType, Header};
use tempfile::tempdir;

const QUOTA: u64 = 1 << 30;

fn work() -> Options {
	Options::work(QUOTA)
}

fn profile() -> Options {
	Options::private(1 << 20, 64)
}

fn packed(root: &Path, options: &Options) -> (Vec<u8>, Written) {
	let mut archive = Vec::new();
	let written = write(root, options, &mut archive).unwrap();
	assert_eq!(verify(&*archive, options).unwrap(), written.sha256);
	(archive, written)
}

fn refusal(root: &Path, options: &Options) -> ArchiveError {
	write(root, options, io::sink()).unwrap_err()
}

fn mode(path: &Path) -> u32 {
	fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

fn chmod(path: &Path, mode: u32) {
	fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
}

/// An archive with one entry of the given kind.
fn single(kind: EntryType, path: &str) -> Vec<u8> {
	let mut tar = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
	let mut header = Header::new_gnu();
	header.set_entry_type(kind);
	header.set_size(0);
	header.set_mode(0o600);
	header.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
	header.set_link_name("/etc/passwd").unwrap();
	header.set_cksum();
	tar.append(&header, io::empty()).unwrap();
	tar.into_inner().unwrap().finish().unwrap()
}

#[test]
fn the_defaults_apply_below_the_rules_of_the_root() {
	let defaults = Rules::load(|_| Ok(io::empty())).unwrap();
	for path in [
		"env",
		"app/node_modules",
		"pkg/.venv",
		"py/__pycache__",
		".pytest_cache",
		".mypy_cache",
		".ruff_cache",
		".tox",
		".gradle",
		".cargo/registry",
	] {
		assert!(defaults.excludes(Path::new(path), true), "{path}");
		assert!(!defaults.excludes(Path::new(path), false), "{path}");
	}
	for path in ["app/env", "target", "build", "dist", ".git", ".cargo/bin"] {
		assert!(!defaults.excludes(Path::new(path), true), "{path}");
	}
	let selected = Rules::load(|_| Ok(&b"*\n!/env/\r\n"[..])).unwrap();
	assert!(!selected.excludes(Path::new("env"), true));
	assert!(!selected.excludes(Path::new(RULES_FILE), false));
	assert!(selected.excludes(Path::new("child/.archiveignore"), false));
}

#[test]
fn a_profile_keeps_private_files_and_no_links() {
	let from = tempdir().unwrap();
	fs::create_dir(from.path().join("nested")).unwrap();
	fs::write(from.path().join(".archiveignore"), "*").unwrap();
	let token = from.path().join("nested/token.json");
	fs::write(&token, "{}").unwrap();
	chmod(&token, 0o644);
	symlink("/etc/hosts", from.path().join("escape")).unwrap();

	let to = tempdir().unwrap();
	let (archive, _) = packed(from.path(), &profile());
	read(&*archive, to.path(), &profile()).unwrap();
	let token = to.path().join("nested/token.json");
	assert_eq!(fs::read(&token).unwrap(), b"{}");
	assert_eq!(mode(&token), 0o600);
	assert!(fs::symlink_metadata(to.path().join("escape")).is_err());
}

#[test]
fn the_scratch_space_comes_back_as_the_agent_left_it() {
	let from = tempdir().unwrap();
	let path = |name: &str| from.path().join(name);
	fs::create_dir(path("env")).unwrap();
	fs::write(path("env/tool"), "transient").unwrap();
	fs::write(path(".aidashignore"), "latest\n").unwrap();
	fs::write(path(".archiveignore"), "*.tmp\n!keep.tmp\n").unwrap();
	fs::write(path("keep.tmp"), "keep").unwrap();
	fs::write(path("discard.tmp"), "discard").unwrap();
	for directory in [
		"closed/deep",
		"sealed",
		".git",
		"dist",
		".agents/skills/pinned",
		".agents/skills/own",
	] {
		fs::create_dir_all(path(directory)).unwrap();
	}
	for (name, content, mode) in [
		("closed/deep/program", "run", 0o755),
		("closed/unreadable", "kept", 0o000),
		("sealed/inside", "kept", 0o644),
		(".git/HEAD", "ref", 0o644),
		("dist/deck", "slides", 0o644),
		(".agents/skills/pinned/SKILL.md", "pinned", 0o444),
		(".agents/skills/own/SKILL.md", "own", 0o644),
	] {
		fs::write(path(name), content).unwrap();
		chmod(&path(name), mode);
	}
	let built = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
	let program = OpenOptions::new()
		.write(true)
		.open(path("closed/deep/program"));
	program.unwrap().set_modified(built).unwrap();
	let links = [
		("latest", "closed/deep".to_owned()),
		("dangling", "/profile/token".to_owned()),
		// Aidash keeps a target to the byte, however it is written.
		("odd", "./closed//deep/.".to_owned()),
		("long", format!("./{}x", "a//".repeat(60))),
	];
	for (name, target) in &links {
		symlink(target, path(name)).unwrap();
	}
	let _socket = UnixListener::bind(path("socket")).unwrap();
	chmod(&path("closed"), 0o555);
	chmod(&path("sealed"), 0o000);

	let options = work().without([PathBuf::from(".agents/skills/pinned")]);
	let (archive, written) = packed(from.path(), &options);
	assert_eq!(written.excluded, ["discard.tmp", "env/", "socket"]);
	assert_eq!(written.excluded_more, 0);
	// Saving leaves the files as they were, so a second look finds no change.
	assert_eq!(mode(&path("closed/unreadable")), 0o000);
	assert_eq!(mode(&path("sealed")), 0o000);
	assert!(path("env/tool").exists());
	let seen = fingerprint(from.path(), &options).unwrap();
	assert_eq!(seen.digest, written.fingerprint);
	assert_eq!(seen.bytes, written.bytes);
	assert!(seen.newest_change.unwrap() > built);

	let to = tempdir().unwrap();
	assert_eq!(
		read(&*archive, to.path(), &options).unwrap(),
		written.sha256
	);
	// The copy of a copy is the same tree.
	assert_eq!(packed(to.path(), &options).1.sha256, written.sha256);
	let path = |name: &str| to.path().join(name);
	for gone in ["env", "discard.tmp", "socket", ".agents/skills/pinned"] {
		assert!(!path(gone).exists(), "{gone}");
	}
	for kept in [
		"keep.tmp",
		".aidashignore",
		".archiveignore",
		".git/HEAD",
		"dist/deck",
		".agents/skills/own/SKILL.md",
	] {
		assert!(path(kept).exists(), "{kept}");
	}
	assert_eq!(fs::read(path("latest/program")).unwrap(), b"run");
	assert_eq!(mode(&path("closed/deep/program")), 0o755);
	assert_eq!(mode(&path("closed/unreadable")), 0o000);
	assert_eq!(mode(&path("closed")), 0o555);
	assert_eq!(mode(&path("sealed")), 0o000);
	let restored = fs::metadata(path("closed/deep/program")).unwrap();
	assert_eq!(restored.modified().unwrap(), built);
	for (name, target) in &links {
		assert_eq!(
			fs::read_link(path(name)).unwrap().as_os_str(),
			target.as_str()
		);
	}
	empty(from.path()).unwrap();
	empty(to.path()).unwrap();
	assert_eq!(fs::read_dir(to.path()).unwrap().count(), 0);
}

#[test]
fn equal_trees_have_equal_digests_and_any_change_makes_another() {
	let (one, two) = (tempdir().unwrap(), tempdir().unwrap());
	for root in [&one, &two] {
		fs::create_dir(root.path().join("a")).unwrap();
		fs::write(root.path().join("a/b"), "same").unwrap();
	}
	let digest = |root: &Path| packed(root, &work()).1;
	let first = digest(one.path());
	assert_eq!(first.sha256, digest(two.path()).sha256);

	let file = two.path().join("a/b");
	OpenOptions::new()
		.write(true)
		.open(&file)
		.unwrap()
		.set_modified(UNIX_EPOCH)
		.unwrap();
	let touched = digest(two.path());
	assert_eq!(first.sha256, touched.sha256);
	assert_ne!(first.fingerprint, touched.fingerprint);

	chmod(&file, 0o755);
	assert_ne!(first.sha256, digest(two.path()).sha256);
	chmod(&file, 0o644);
	fs::write(&file, "more").unwrap();
	assert_ne!(first.sha256, digest(two.path()).sha256);
	fs::write(&file, "same").unwrap();
	assert_eq!(first.sha256, digest(two.path()).sha256);
	symlink("a", two.path().join("c")).unwrap();
	assert_ne!(first.sha256, digest(two.path()).sha256);
}

/// Changes the tree after some output, when the reader is inside the largest file.
struct Changing<F>(Option<F>, usize);

impl<F: FnOnce()> Write for Changing<F> {
	fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
		self.1 += bytes.len();
		if self.1 > 1 << 16
			&& let Some(change) = self.0.take()
		{
			change();
		}
		Ok(bytes.len())
	}
	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

#[test]
fn a_tree_that_changes_during_the_save_is_no_recovery_point() {
	type Change = fn(&Path);
	let changes: [(&str, Change); 6] = [
		("truncated", |root| {
			let file = OpenOptions::new().write(true).open(root.join("log"));
			file.unwrap().set_len(0).unwrap();
		}),
		("rewritten behind the reader", |root| {
			fs::write(root.join("a"), "other").unwrap();
		}),
		("truncated ahead of the reader", |root| {
			let file = OpenOptions::new().write(true).open(root.join("next"));
			file.unwrap().set_len(0).unwrap();
		}),
		("added behind the reader", |root| {
			fs::write(root.join("0"), "new").unwrap();
		}),
		("removed behind the reader", |root| {
			fs::remove_file(root.join("a")).unwrap();
		}),
		("grown over the quota", |root| {
			fs::write(root.join("next"), vec![0; 1 << 21]).unwrap();
		}),
	];
	for (name, change) in changes {
		let from = tempdir().unwrap();
		let root = from.path();
		fs::write(root.join("a"), "whole").unwrap();
		let noise = File::open("/dev/urandom").unwrap();
		let mut log = File::create(root.join("log")).unwrap();
		io::copy(&mut io::Read::take(noise, 1 << 20), &mut log).unwrap();
		fs::write(root.join("next"), "whole").unwrap();
		let options = Options::work(2 << 20);
		let output = Changing(Some(|| change(root)), 0);
		let refused = write(root, &options, output).unwrap_err();
		assert!(
			matches!(refused, ArchiveError::Unstable),
			"{name}: {refused}"
		);
	}

	// What the rules leave out may change at any time.
	let from = tempdir().unwrap();
	fs::create_dir(from.path().join("env")).unwrap();
	fs::write(from.path().join("kept"), "whole").unwrap();
	let change = || fs::write(from.path().join("env/new"), "x").unwrap();
	write(from.path(), &work(), Changing(Some(change), 1 << 16)).unwrap();
	assert!(from.path().join("env/new").exists());
}

#[test]
fn each_reason_against_a_save_is_told_apart() {
	let from = tempdir().unwrap();
	let rules = from.path().join(RULES_FILE);
	for (content, expected) in [
		(&b"ok\n[bad\n"[..], Some(2)),
		(b"ok\n\n\xff\n", Some(3)),
		(&[b'#'; 64 * 1024 + 1], None),
	] {
		fs::write(&rules, content).unwrap();
		let refused = refusal(from.path(), &work());
		assert!(
			matches!(refused, ArchiveError::InvalidRules { line } if line == expected),
			"{refused}"
		);
	}
	fs::remove_file(&rules).unwrap();
	symlink("/etc/hosts", &rules).unwrap();
	assert!(matches!(
		refusal(from.path(), &work()),
		ArchiveError::InvalidRules { line: None }
	));
	fs::remove_file(&rules).unwrap();
	fs::write(&rules, "*.tmp\n").unwrap();
	chmod(&rules, 0o000);
	assert!(matches!(
		refusal(from.path(), &work()),
		ArchiveError::InvalidRules { line: None }
	));
	chmod(&rules, 0o644);
	fs::remove_file(&rules).unwrap();

	fs::create_dir_all(from.path().join("app/data")).unwrap();
	fs::write(from.path().join("app/data/one"), vec![1; 1000]).unwrap();
	fs::write(from.path().join("app/data/two"), vec![1; 1000]).unwrap();
	fs::write(from.path().join("small"), "1").unwrap();
	match refusal(from.path(), &Options::work(1024)) {
		ArchiveError::QuotaExceeded {
			bytes,
			limit,
			largest,
		} => {
			assert_eq!((bytes, limit), (2001, 1024));
			let expected = [("app/data".to_owned(), 2000), ("small".to_owned(), 1)];
			assert_eq!(largest, expected);
		}
		other => panic!("{other}"),
	}
	// The quota counts what is saved, not what is there.
	fs::write(&rules, "data/\n").unwrap();
	write(from.path(), &Options::work(1024), io::sink()).unwrap();
	let few = Options {
		max_entries: 2,
		..work()
	};
	assert!(matches!(
		refusal(from.path(), &few),
		ArchiveError::TooManyFiles { limit: 2 }
	));

	let pipe = std::process::Command::new("mkfifo")
		.arg(from.path().join("app/pipe"))
		.status();
	assert!(pipe.unwrap().success());
	match refusal(from.path(), &work()) {
		ArchiveError::UnsupportedFile { path } => assert_eq!(path, "app/pipe"),
		other => panic!("{other}"),
	}
}

#[test]
fn only_the_first_excluded_paths_are_named() {
	let from = tempdir().unwrap();
	fs::write(from.path().join(RULES_FILE), "*.tmp\n").unwrap();
	for index in 0..MAX_EXCLUDED + 3 {
		fs::write(from.path().join(format!("{index:03}.tmp")), "").unwrap();
	}
	let (_, written) = packed(from.path(), &work());
	assert_eq!(written.excluded.len(), MAX_EXCLUDED);
	assert_eq!(written.excluded_more, 3);
}

#[test]
fn an_archive_that_leads_out_is_too_large_or_is_damaged_is_refused() {
	let to = tempdir().unwrap();
	for (options, archive) in [
		(profile(), single(EntryType::Symlink, "link")),
		(work(), single(EntryType::Fifo, "pipe")),
		(work(), single(EntryType::Regular, "../escape")),
		(work(), single(EntryType::Regular, "/etc/escape")),
		(work(), single(EntryType::Directory, "./")),
		(work(), Vec::new()),
	] {
		assert!(verify(&*archive, &options).is_err());
		assert!(read(&*archive, to.path(), &options).is_err());
	}
	assert!(!to.path().parent().unwrap().join("escape").exists());

	let from = tempdir().unwrap();
	fs::write(from.path().join("big"), vec![1; 2048]).unwrap();
	let (archive, written) = packed(from.path(), &work());
	assert!(verify(&*archive, &Options::work(1024)).is_err());
	let none = Options {
		max_entries: 0,
		..work()
	};
	assert!(verify(&*archive, &none).is_err());
	for cut in [1, archive.len() / 2, archive.len() - 1] {
		assert!(verify(&archive[..cut], &work()).is_err(), "{cut}");
	}
	for index in 10..archive.len() {
		let mut damaged = archive.clone();
		damaged[index] ^= 0x10;
		let found = verify(&*damaged, &work());
		assert!(
			found.is_err() || found.unwrap() == written.sha256,
			"{index}"
		);
	}
}

#[test]
fn failed_saves_restore_directory_modes_and_honor_cancellation() {
	let from = tempdir().unwrap();
	let sealed = from.path().join("sealed");
	fs::create_dir(&sealed).unwrap();
	fs::write(sealed.join("one"), "1").unwrap();
	fs::write(sealed.join("two"), "2").unwrap();
	chmod(&sealed, 0o000);
	let few = Options {
		max_entries: 1,
		..work()
	};
	assert!(matches!(
		refusal(from.path(), &few),
		ArchiveError::TooManyFiles { limit: 1 }
	));
	assert_eq!(mode(&sealed), 0o000);
	chmod(&sealed, 0o700);

	// Cooperative cancellation stops reading mid-archive with Interrupted.
	let cancel = Arc::new(AtomicBool::new(false));
	let noise = File::open("/dev/urandom").unwrap();
	let mut big = File::create(from.path().join("big")).unwrap();
	io::copy(&mut io::Read::take(noise, 1 << 20), &mut big).unwrap();
	let trigger = cancel.clone();
	let output = Changing(Some(move || trigger.store(true, Ordering::Relaxed)), 0);
	let refused = write(from.path(), &work().cancel_on(cancel), output).unwrap_err();
	assert!(matches!(refused, ArchiveError::Cancelled), "{refused}");
	assert!(!crate::walk::is_valid_entry_name(&[0xff, b'a']));
	assert!(crate::walk::is_valid_entry_name(b"utf8-name.txt"));
}

#[test]
fn fdinfo_write_flag_matches_gvisor_and_linux_octal_flags() {
	// Measured on runsc 20260921.0: O_WRONLY = 02400001.
	assert_eq!(
		parse_fdinfo_write_flag("pos:\t0\nflags:\t02400001\nmnt_id:\t42\n"),
		Some(true)
	);
	assert_eq!(parse_fdinfo_write_flag("flags:\t0100002\n"), Some(true));
	assert_eq!(parse_fdinfo_write_flag("flags:\t02400000\n"), Some(false));
	assert_eq!(parse_fdinfo_write_flag("pos:\t0\n"), None);
}

#[test]
fn package_inventory_diff_and_source_sanitization() {
	use crate::packages::{
		PackageChangeKind, PackageManager, diff, inventory, parse_rpm_qa, sanitize_source,
	};

	assert_eq!(
		sanitize_source("https://user:secret@deb.debian.org/debian?token=abc#frag"),
		Some("https://deb.debian.org/debian".into())
	);
	assert_eq!(
		sanitize_source("user:pass@archive.ubuntu.com/ubuntu?x=1"),
		Some("archive.ubuntu.com/ubuntu".into())
	);
	assert_eq!(sanitize_source("   "), None);

	let root = tempdir().unwrap();
	let dpkg_dir = root.path().join("var/lib/dpkg");
	let apt_dir = root.path().join("var/lib/apt/lists");
	let apk_dir = root.path().join("lib/apk/db");
	let apk_etc = root.path().join("etc/apk");
	fs::create_dir_all(&dpkg_dir).unwrap();
	fs::create_dir_all(&apt_dir).unwrap();
	fs::create_dir_all(&apk_dir).unwrap();
	fs::create_dir_all(&apk_etc).unwrap();

	fs::write(
		dpkg_dir.join("status"),
		"Package: jq\nStatus: install ok installed\nVersion: 1.6-2.1\n\n\
		 Package: removed-pkg\nStatus: deinstall ok config-files\nVersion: 0.1\n\n\
		 Package: local-tool\nStatus: install ok installed\nVersion: 2.0\n",
	)
	.unwrap();
	fs::write(
		apt_dir.join("deb.debian.org_debian_dists_bookworm_main_binary-amd64_Packages"),
		"Package: jq\nVersion: 1.6-2.1\n",
	)
	.unwrap();
	fs::write(
		apk_etc.join("repositories"),
		"# comment\nhttps://tok:sec@dl-cdn.alpinelinux.org/alpine/v3.20/main?k=v\n",
	)
	.unwrap();
	fs::write(apk_dir.join("installed"), "P:musl\nV:1.2.5-r0\n\n").unwrap();

	let before = inventory(root.path());
	assert_eq!(before.len(), 3);
	assert_eq!(before[0].manager, PackageManager::Dpkg);
	assert_eq!(before[0].name, "jq");
	assert_eq!(
		before[0].source.as_deref(),
		Some("deb.debian.org/debian bookworm/main")
	);
	assert_eq!(before[1].name, "local-tool");
	assert_eq!(before[1].source, None);
	assert_eq!(before[2].manager, PackageManager::Apk);
	assert_eq!(before[2].name, "musl");
	assert_eq!(
		before[2].source.as_deref(),
		Some("https://dl-cdn.alpinelinux.org/alpine/v3.20/main")
	);

	// Upgrade jq, remove local-tool, install ripgrep.
	fs::write(
		dpkg_dir.join("status"),
		"Package: jq\nStatus: install ok installed\nVersion: 1.7-1\n\n\
		 Package: ripgrep\nStatus: install ok installed\nVersion: 14.1.0\n",
	)
	.unwrap();
	let after = inventory(root.path());
	let changes = diff(&before, &after);
	assert_eq!(changes.len(), 3);
	assert!(
		changes
			.iter()
			.any(|c| c.change == PackageChangeKind::Upgraded
				&& c.name == "jq"
				&& c.previous.as_deref() == Some("1.6-2.1")
				&& c.version.as_deref() == Some("1.7-1"))
	);
	assert!(
		changes
			.iter()
			.any(|c| c.change == PackageChangeKind::Installed
				&& c.name == "ripgrep"
				&& c.version.as_deref() == Some("14.1.0"))
	);
	assert!(
		changes
			.iter()
			.any(|c| c.change == PackageChangeKind::Removed
				&& c.name == "local-tool"
				&& c.previous.as_deref() == Some("2.0")
				&& c.version.is_none())
	);

	let rpms = parse_rpm_qa("curl\t8.5.0-1.el9\tFedora\nopenssl\t3.0.7\t(none)\nbadline\n");
	assert_eq!(rpms.len(), 2);
	assert_eq!(rpms[0].manager, PackageManager::Rpm);
	assert_eq!(rpms[0].source.as_deref(), Some("Fedora"));
	assert_eq!(rpms[1].source, None);
}
