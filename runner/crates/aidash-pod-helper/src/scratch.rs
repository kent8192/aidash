//! Work-only checkpoints. No bytes leave the helper until the entire gzip
//! stream has been closed and read back with the shared recovery reader.
use super::*;
use aidash_runner_protocol::task::{
	ObservedPackage, PackageInventoryResponse, ScratchArchiveErrorDetail as Detail,
	ScratchArchiveFacts, ScratchArchiveWritten, ScratchFingerprint,
};
use aidash_scratch_archive::{self as archive, ArchiveError, Options};
use sha2::{Digest, Sha256};
use std::io::Seek;

fn refusal(error: ArchiveError) -> anyhow::Error {
	let detail = match error {
		ArchiveError::InvalidRules { line } => Detail::InvalidRules { line },
		ArchiveError::QuotaExceeded {
			bytes,
			limit,
			largest,
		} => Detail::QuotaExceeded {
			bytes,
			limit,
			largest,
		},
		ArchiveError::TooManyFiles { limit } => Detail::TooManyFiles { limit },
		ArchiveError::UnsupportedFile { path } => Detail::UnsupportedFile { path },
		ArchiveError::Unstable | ArchiveError::Cancelled | ArchiveError::Io(_) => Detail::Unstable,
	};
	anyhow::anyhow!("{}", json!(detail))
}

pub fn run(args: &[&str]) -> Result<()> {
	let [op, root, quota, flags @ ..] = args else {
		bail!("invalid scratch arguments")
	};
	let quota: u64 = quota.parse()?;
	let options = Options::work(quota);
	let root = Path::new(root);
	let invalid_root = || refusal(ArchiveError::UnsupportedFile { path: ".".into() });
	directory(root).map_err(|_| invalid_root())?;
	// The supervisor's work mount is the only replaceable part of Pod storage.
	let state = operations::base();
	let spool = if root.starts_with(&state) {
		if root != state.join("image-root/rootfs/work") && root != state.join("scratch") {
			return Err(invalid_root());
		}
		state
	} else {
		env::temp_dir()
	};
	let result = match (*op, flags) {
		("scratch-fingerprint", []) => fingerprint(root, &options),
		("scratch-archive", flags) => {
			let mut unfiltered = false;
			let mut require_quiet = false;
			let mut expected_fingerprint: Option<&str> = None;
			let mut iter = flags.iter().copied();
			while let Some(flag) = iter.next() {
				match flag {
					"--unfiltered" if !unfiltered => unfiltered = true,
					"--require-quiet" if !require_quiet => require_quiet = true,
					"--expected-fingerprint" if expected_fingerprint.is_none() => {
						let digest = iter
							.next()
							.filter(|d| {
								d.len() == 64
									&& d.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
							})
							.ok_or_else(|| anyhow::anyhow!("invalid expected fingerprint"))?;
						expected_fingerprint = Some(digest);
					}
					_ => bail!("invalid scratch arguments"),
				}
			}
			let capture_options = if unfiltered {
				Options::raw(quota)
			} else {
				options
			};
			capture(
				root,
				&capture_options,
				&spool,
				expected_fingerprint,
				require_quiet,
			)
		}
		("scratch-restore", [] | ["--replace"]) => {
			restore(root, &Options::raw(quota), &spool, !flags.is_empty())
		}
		_ => bail!("invalid scratch arguments"),
	};
	result.map_err(refusal)
}

fn fingerprint(root: &Path, options: &Options) -> Result<(), ArchiveError> {
	let fp = archive::fingerprint(root, options)?;
	let newest_duration = fp
		.newest_change
		.and_then(|time| time.duration_since(UNIX_EPOCH).ok());
	let newest_change_unix = newest_duration.map(|d| d.as_secs() as i64);
	// Round up sub-millisecond remainders so quiet-window enforcement never
	// cuts short a 5-second quiet period due to truncation (ADR 0295 R2-M2).
	let newest_change_unix_ms = newest_duration.map(|d| {
		(d.as_secs() as i64)
			.saturating_mul(1_000)
			.saturating_add(i64::from(d.subsec_millis()))
			.saturating_add(i64::from(d.subsec_nanos() % 1_000_000 != 0))
	});
	let answer = ScratchFingerprint {
		digest: fp.digest,
		newest_change_unix,
		newest_change_unix_ms,
		bytes: fp.bytes,
		open_writers: fp.open_writers,
		excluded: fp.excluded,
		excluded_more: fp.excluded_more,
	};
	writeln!(io::stdout().lock(), "{}", json!(answer))?;
	Ok(())
}

fn capture(
	root: &Path,
	options: &Options,
	spool: &Path,
	expected_fingerprint: Option<&str>,
	require_quiet: bool,
) -> Result<(), ArchiveError> {
	let mut file = tempfile::tempfile_in(spool)?;
	let written = archive::write_checked(
		root,
		options,
		expected_fingerprint,
		require_quiet,
		&mut file,
	)?;
	file.rewind()?;
	let mut hash = Sha256::new();
	io::copy(&mut file, &mut hash)?;
	file.rewind()?;
	if archive::verify(&mut file, options)? != written.sha256 {
		return Err(ArchiveError::Unstable);
	}
	let facts = ScratchArchiveFacts {
		sha256: written.sha256,
		bytes: written.bytes,
		fingerprint: written.fingerprint,
		excluded: written.excluded,
		excluded_more: written.excluded_more,
	};
	// One JSON line, then raw gzip. The transport digest covers the exact
	// compressed bytes and is stripped before publishing the facts over HTTP.
	let mut frame = json!(facts);
	frame["gzip_sha256"] = json!(format!("{:x}", hash.finalize()));
	file.rewind()?;
	let mut out = io::stdout().lock();
	writeln!(out, "{frame}")?;
	io::copy(&mut file, &mut out)?;
	Ok(())
}

fn restore(
	root: &Path,
	options: &Options,
	spool: &Path,
	replace: bool,
) -> Result<(), ArchiveError> {
	let mut file = tempfile::tempfile_in(spool)?;
	io::copy(&mut io::stdin().lock(), &mut file)?;
	file.rewind()?;
	// Reject a corrupt upload before deleting anything. The shared reader
	// requires an empty root, including when an old entry is a symlink.
	let expected =
		archive::verify(&mut file, options).map_err(|_| ArchiveError::UnsupportedFile {
			path: "<stdin>".into(),
		})?;
	file.rewind()?;
	if replace {
		archive::empty(root)?;
	} else if fs::read_dir(root)?.next().transpose()?.is_some() {
		return Err(ArchiveError::Unstable);
	}
	let sha256 = archive::read(file, root, options)?;
	if sha256 != expected {
		return Err(ArchiveError::Unstable);
	}
	let bytes = archive::fingerprint(root, options)?.bytes;
	writeln!(
		io::stdout().lock(),
		"{}",
		json!(ScratchArchiveWritten { bytes, sha256 })
	)?;
	Ok(())
}

pub fn packages(rootfs: &Path) -> Result<()> {
	directory(rootfs)?;
	#[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
	let mut inventory = archive::packages::inventory(rootfs);
	#[cfg(target_os = "linux")]
	if inventory.packages.is_empty()
		&& (rootfs.join("var/lib/rpm").try_exists()?
			|| rootfs.join("usr/lib/sysimage/rpm").try_exists()?)
	{
		let rpm_inventory = rpm(rootfs)?;
		inventory.complete &= rpm_inventory.complete;
		inventory.packages = rpm_inventory.packages;
		for manager in rpm_inventory.present_managers {
			if !inventory.present_managers.contains(&manager) {
				inventory.present_managers.push(manager);
			}
		}
	}
	let present_managers = inventory
		.present_managers
		.into_iter()
		.map(|m| m.as_str().into())
		.collect();
	let packages = inventory
		.packages
		.into_iter()
		.map(|p| ObservedPackage {
			manager: p.manager.as_str().into(),
			name: p.name,
			version: p.version,
			source: p.source,
		})
		.collect();
	serde_json::to_writer(
		io::stdout().lock(),
		&PackageInventoryResponse {
			packages,
			complete: inventory.complete,
			present_managers,
		},
	)?;
	Ok(())
}

#[cfg(target_os = "linux")]
fn rpm(rootfs: &Path) -> Result<archive::packages::PackageInventory> {
	use archive::packages::{MAX_RPM_OUTPUT_BYTES, parse_rpm_qa};
	use std::{
		os::unix::process::CommandExt,
		process::{Command, Stdio},
	};
	// Re-enter through guest-exec so the image's rpm only ever runs with the
	// normal guest's chroot, capability, descriptor and process restrictions.
	let mut child = Command::new(env::current_exe()?)
		.args(["guest-exec", "normal"])
		.arg(rootfs)
		.args([".", "rpm", "-qa", "--qf", r"%{NAME}\t%{EVR}\t%{VENDOR}\n"])
		.process_group(0)
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::null())
		.spawn()?;
	let result = (|| {
		let end = Instant::now() + Duration::from_secs(10);
		let mut pipe = child.stdout.take().context("missing rpm output")?;
		rustix::fs::fcntl_setfl(&pipe, rustix::fs::OFlags::NONBLOCK)?;
		let mut output = Vec::new();
		let mut buffer = [0; 16384];
		loop {
			ensure!(Instant::now() < end, "rpm timed out");
			match pipe.read(&mut buffer) {
				Ok(0) => break,
				Ok(n) => {
					ensure!(
						output.len() + n <= MAX_RPM_OUTPUT_BYTES,
						"rpm output too large"
					);
					output.extend_from_slice(&buffer[..n]);
				}
				Err(e) if e.kind() == io::ErrorKind::WouldBlock => sleep(Duration::from_millis(5)),
				Err(e) => return Err(e.into()),
			}
		}
		loop {
			ensure!(Instant::now() < end, "rpm timed out");
			if let Some(status) = child.try_wait()? {
				ensure!(status.success(), "rpm query failed");
				return Ok(parse_rpm_qa(&String::from_utf8_lossy(&output)));
			}
			sleep(Duration::from_millis(5));
		}
	})();
	if result.is_err() {
		unsafe {
			libc::kill(-(child.id() as i32), libc::SIGKILL);
		}
		let _ = child.wait();
	}
	result
}
