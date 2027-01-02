//! Streaming OCI layer and single-file malware scanner with decompression-bomb protection.
//!
//! Every layer tar is walked independently without applying whiteouts, so regular files
//! introduced in a lower layer and deleted by a whiteout in a later layer are still streamed
//! to `clamd` (`notes/adr0295/IN.md` traps).
use crate::clamd::{self, ClamOutcome};
use aidash_runner_protocol::inspection::{FileScanResultWire, FileScanVerdictWire};
use flate2::read::MultiGzDecoder;
use std::{
	collections::BTreeSet,
	fs::File,
	io::{self, BufReader, Read, Seek, SeekFrom},
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
	time::Duration,
};
use tar::Archive;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compression {
	Plain,
	Gzip,
	Zstd,
}

pub fn detect_compression(path: &Path) -> io::Result<Compression> {
	let mut file = File::open(path)?;
	let mut magic = [0u8; 4];
	let n = file.read(&mut magic)?;
	if n >= 2 && magic[0] == 0x1f && magic[1] == 0x8b {
		return Ok(Compression::Gzip);
	}
	if n >= 4 && magic == [0x28, 0xb5, 0x2f, 0xfd] {
		return Ok(Compression::Zstd);
	}
	Ok(Compression::Plain)
}

pub fn looks_like_tar_archive(path: &Path) -> bool {
	match detect_compression(path) {
		Ok(Compression::Gzip | Compression::Zstd) => true,
		Ok(Compression::Plain) => {
			let Ok(mut file) = File::open(path) else {
				return false;
			};
			if file.seek(SeekFrom::Start(257)).is_err() {
				return false;
			}
			let mut magic = [0u8; 5];
			file.read_exact(&mut magic).is_ok() && &magic == b"ustar"
		}
		Err(_) => false,
	}
}

struct BudgetReader<R> {
	inner: R,
	used: Arc<AtomicU64>,
	limit: u64,
	exceeded: Arc<AtomicBool>,
}

impl<R: Read> Read for BudgetReader<R> {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		if self.exceeded.load(Ordering::Relaxed) {
			return Err(io::Error::other("decompression budget exceeded"));
		}
		let n = self.inner.read(buf)?;
		if n == 0 {
			return Ok(0);
		}
		let prev = self.used.fetch_add(n as u64, Ordering::Relaxed);
		if prev.saturating_add(n as u64) > self.limit {
			self.exceeded.store(true, Ordering::Relaxed);
			return Err(io::Error::other("decompression budget exceeded"));
		}
		Ok(n)
	}
}

struct CountingReader<'a, R> {
	inner: &'a mut R,
	bytes: u64,
}

impl<R: Read> Read for CountingReader<'_, R> {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		let n = self.inner.read(buf)?;
		self.bytes = self.bytes.saturating_add(n as u64);
		Ok(n)
	}
}

fn open_layer_reader(path: &Path) -> io::Result<Box<dyn Read>> {
	let compression = detect_compression(path)?;
	let file = BufReader::new(File::open(path)?);
	match compression {
		Compression::Plain => Ok(Box::new(file)),
		Compression::Gzip => Ok(Box::new(MultiGzDecoder::new(file))),
		Compression::Zstd => {
			let decoder = zstd::stream::read::Decoder::new(file)?;
			Ok(Box::new(decoder))
		}
	}
}

/// Stream every regular file of every layer tar to `clamd` with a shared per-platform
/// uncompressed byte ceiling and per-file size ceiling.
pub fn scan_platform_layers(
	layer_paths: &[PathBuf],
	clamd_socket: &Path,
	max_uncompressed_bytes: u64,
	max_file_bytes: u64,
	clamd_timeout: Duration,
) -> FileScanResultWire {
	let used = Arc::new(AtomicU64::new(0));
	let exceeded = Arc::new(AtomicBool::new(false));
	let mut scanned_files: u64 = 0;
	let mut scanned_bytes: u64 = 0;
	let mut signatures: BTreeSet<String> = BTreeSet::new();
	let mut incomplete_reason: Option<String> = None;

	for layer_path in layer_paths {
		if exceeded.load(Ordering::Relaxed) {
			break;
		}
		let raw_reader = match open_layer_reader(layer_path) {
			Ok(reader) => reader,
			Err(err) => {
				incomplete_reason.get_or_insert_with(|| {
					format!(
						"failed to open layer {}: {err}",
						layer_path
							.file_name()
							.and_then(|s| s.to_str())
							.unwrap_or("blob")
					)
				});
				continue;
			}
		};
		let reader = BudgetReader {
			inner: raw_reader,
			used: Arc::clone(&used),
			limit: max_uncompressed_bytes,
			exceeded: Arc::clone(&exceeded),
		};
		let mut archive = Archive::new(reader);
		let entries = match archive.entries() {
			Ok(entries) => entries,
			Err(err) => {
				if exceeded.load(Ordering::Relaxed) {
					incomplete_reason.get_or_insert_with(|| {
						format!(
							"uncompressed layer size exceeded limit ({max_uncompressed_bytes} bytes)"
						)
					});
					break;
				}
				incomplete_reason
					.get_or_insert_with(|| format!("invalid layer tar archive: {err}"));
				continue;
			}
		};

		for entry_res in entries {
			let mut entry = match entry_res {
				Ok(entry) => entry,
				Err(err) => {
					if exceeded.load(Ordering::Relaxed) {
						incomplete_reason.get_or_insert_with(|| {
							format!(
								"uncompressed layer size exceeded limit ({max_uncompressed_bytes} bytes)"
							)
						});
					} else {
						incomplete_reason
							.get_or_insert_with(|| format!("corrupt tar entry: {err}"));
					}
					break;
				}
			};
			if !entry.header().entry_type().is_file() {
				continue;
			}
			let entry_size = entry.size();
			let entry_path = entry
				.path()
				.map(|p| p.display().to_string())
				.unwrap_or_else(|_| "<unknown>".into());
			if entry_size > max_file_bytes {
				incomplete_reason.get_or_insert_with(|| {
					format!(
						"file '{entry_path}' exceeds max scan size ({entry_size} > {max_file_bytes} bytes)"
					)
				});
				scanned_files = scanned_files.saturating_add(1);
				scanned_bytes = scanned_bytes.saturating_add(entry_size);
				// Drain entry through BudgetReader so an oversized file also trips the
				// per-platform decompression bomb cap without skipping bomb detection.
				let mut sink = io::sink();
				if io::copy(&mut entry, &mut sink).is_err() && exceeded.load(Ordering::Relaxed) {
					incomplete_reason = Some(format!(
						"uncompressed layer size exceeded limit ({max_uncompressed_bytes} bytes)"
					));
					break;
				}
				continue;
			}

			let mut counting = CountingReader {
				inner: &mut entry,
				bytes: 0,
			};
			let outcome =
				clamd::scan_reader_sync(clamd_socket, &mut counting, max_file_bytes, clamd_timeout);
			scanned_files = scanned_files.saturating_add(1);
			scanned_bytes = scanned_bytes.saturating_add(counting.bytes);

			if exceeded.load(Ordering::Relaxed) {
				incomplete_reason.get_or_insert_with(|| {
					format!(
						"uncompressed layer size exceeded limit ({max_uncompressed_bytes} bytes)"
					)
				});
				break;
			}

			match outcome {
				ClamOutcome::Clean => {}
				ClamOutcome::Malware(sig) => {
					signatures.insert(sig);
				}
				ClamOutcome::Incomplete(reason) => {
					incomplete_reason.get_or_insert(reason);
				}
			}
		}
	}

	let verdict = if !signatures.is_empty() {
		FileScanVerdictWire::Malware {
			signatures: signatures.into_iter().collect(),
		}
	} else if let Some(reason) = incomplete_reason {
		FileScanVerdictWire::Incomplete { reason }
	} else {
		FileScanVerdictWire::Clean
	};

	FileScanResultWire {
		verdict,
		files: scanned_files,
		bytes: scanned_bytes,
	}
}

/// Scan a single uploaded file or package archive through `clamd`.
pub fn scan_single_file(
	path: &Path,
	clamd_socket: &Path,
	max_uncompressed_bytes: u64,
	max_file_bytes: u64,
	clamd_timeout: Duration,
) -> FileScanResultWire {
	let metadata = match std::fs::metadata(path) {
		Ok(meta) => meta,
		Err(err) => {
			return FileScanResultWire {
				verdict: FileScanVerdictWire::Incomplete {
					reason: format!("failed to stat uploaded file: {err}"),
				},
				files: 0,
				bytes: 0,
			};
		}
	};
	let file_size = metadata.len();
	if file_size > max_file_bytes {
		return FileScanResultWire {
			verdict: FileScanVerdictWire::Incomplete {
				reason: format!(
					"file exceeds max scan size ({file_size} > {max_file_bytes} bytes)"
				),
			},
			files: 1,
			bytes: file_size,
		};
	}

	let mut signatures = BTreeSet::new();
	let mut incomplete_reason = None;

	match File::open(path) {
		Ok(mut file) => {
			match clamd::scan_reader_sync(clamd_socket, &mut file, max_file_bytes, clamd_timeout) {
				ClamOutcome::Clean => {}
				ClamOutcome::Malware(sig) => {
					signatures.insert(sig);
				}
				ClamOutcome::Incomplete(reason) => {
					incomplete_reason.get_or_insert(reason);
				}
			}
		}
		Err(err) => {
			incomplete_reason.get_or_insert_with(|| format!("failed to open uploaded file: {err}"));
		}
	}

	let mut total_files = 1u64;
	let mut total_bytes = file_size;

	if looks_like_tar_archive(path) {
		let nested = scan_platform_layers(
			&[path.to_path_buf()],
			clamd_socket,
			max_uncompressed_bytes,
			max_file_bytes,
			clamd_timeout,
		);
		if nested.files > 0 {
			total_files = nested.files;
			total_bytes = nested.bytes;
			match nested.verdict {
				FileScanVerdictWire::Clean | FileScanVerdictWire::NotScanned => {}
				FileScanVerdictWire::Malware {
					signatures: nested_sigs,
				} => {
					signatures.extend(nested_sigs);
				}
				FileScanVerdictWire::Incomplete { reason } => {
					// Only propagate archive-unpack incomplete errors when raw stream wasn't already clean
					// or when the error is a real limit/timeout/bomb condition.
					if reason.contains("limit")
						|| reason.contains("exceed")
						|| reason.contains("timed out")
					{
						incomplete_reason.get_or_insert(reason);
					}
				}
			}
		}
	}

	let verdict = if !signatures.is_empty() {
		FileScanVerdictWire::Malware {
			signatures: signatures.into_iter().collect(),
		}
	} else if let Some(reason) = incomplete_reason {
		FileScanVerdictWire::Incomplete { reason }
	} else {
		FileScanVerdictWire::Clean
	};

	FileScanResultWire {
		verdict,
		files: total_files,
		bytes: total_bytes,
	}
}
