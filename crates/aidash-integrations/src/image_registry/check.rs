//! OCI image configuration and layer tar header compatibility checks (`IM17`-`IM19`).
//!
//! Validates:
//! - Linux config with `ENV` <= 131,072 bytes
//! - No device nodes (`b'3'`, `b'4'`) or FIFOs (`b'6'`) in any layer
//! - `/bin/sh` present and executable after OCI whiteouts and symlink resolution
//! - `has_python` detection via executable `python3` on image `PATH`

use crate::{Error, Result};
use flate2::read::GzDecoder;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{self, Read};

/// Maximum cumulative byte size of `config.Env` strings (128 KiB).
pub const MAX_ENV_BYTES: usize = 131_072;
const BLOCK: u64 = 512;
const MAX_TAR_ENTRIES: usize = 500_000;
const MAX_SYMLINK_HOPS: usize = 16;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct OciImageConfig {
	#[serde(default)]
	pub os: String,
	#[serde(default)]
	pub architecture: String,
	#[serde(default)]
	pub config: Option<OciRuntimeConfig>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct OciRuntimeConfig {
	#[serde(rename = "Env", default)]
	pub env: Vec<String>,
}

impl OciImageConfig {
	pub fn validate_env(&self) -> Result<()> {
		let total: usize = self
			.config
			.as_ref()
			.map(|c| c.env.iter().map(String::len).sum())
			.unwrap_or(0);
		if total > MAX_ENV_BYTES {
			return Err(Error::Unprocessable(format!(
				"Image ENV size ({total} bytes) exceeds maximum of {MAX_ENV_BYTES} bytes"
			)));
		}
		Ok(())
	}

	pub fn path_dirs(&self) -> Vec<String> {
		if let Some(cfg) = &self.config {
			for entry in &cfg.env {
				if let Some(val) = entry.strip_prefix("PATH=") {
					let dirs: Vec<String> = val
						.split(':')
						.filter(|s| !s.is_empty())
						.map(normalize_abs_path)
						.collect();
					if !dirs.is_empty() {
						return dirs;
					}
				}
			}
		}
		vec![
			"/usr/local/sbin".into(),
			"/usr/local/bin".into(),
			"/usr/sbin".into(),
			"/usr/bin".into(),
			"/sbin".into(),
			"/bin".into(),
		]
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FsEntry {
	File { executable: bool },
	Dir,
	Symlink { target: String },
}

/// Cumulative root filesystem view across OCI layers (headers only, no extraction).
#[derive(Debug, Default)]
pub struct LayerFsChecker {
	entries: BTreeMap<String, FsEntry>,
	seen_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerCompression {
	Gzip,
	Plain,
}

impl LayerFsChecker {
	pub fn new() -> Self {
		Self::default()
	}

	/// Inspect one OCI layer tar archive from bottom to top, applying OCI whiteouts.
	pub fn apply_layer(&mut self, bytes: &[u8], compression: LayerCompression) -> Result<()> {
		match compression {
			LayerCompression::Gzip => self.read_tar(GzDecoder::new(bytes)),
			LayerCompression::Plain => self.read_tar(bytes),
		}
	}

	fn read_tar<R: Read>(&mut self, mut input: R) -> Result<()> {
		const MAX_NAME: u64 = 64 * 1024;
		let damaged = |e: io::Error| {
			Error::Unprocessable(format!("Image layer tar archive is unreadable: {e}"))
		};
		let mut long_name: Option<String> = None;
		let mut long_link: Option<String> = None;

		loop {
			let mut header = [0_u8; BLOCK as usize];
			match read_full_block(&mut input, &mut header).map_err(damaged)? {
				false => return Ok(()),
				true if header.iter().all(|b| *b == 0) => return Ok(()),
				true => {}
			}
			let size = parse_tar_size(&header[124..136])?;
			let mode = parse_tar_octal(&header[100..108]).unwrap_or(0);
			let padding = size.next_multiple_of(BLOCK) - size;
			let kind = header[156];

			match kind {
				// PAX extended header
				b'x' => {
					if size > MAX_NAME {
						return Err(Error::Unprocessable(
							"Image layer contains oversized PAX header".into(),
						));
					}
					let mut data = Vec::new();
					(&mut input)
						.take(size)
						.read_to_end(&mut data)
						.map_err(damaged)?;
					parse_pax(&data, &mut long_name, &mut long_link)?;
				}
				// PAX global header
				b'g' => {
					skip_bytes(&mut input, size).map_err(damaged)?;
				}
				// GNU long name
				b'L' => {
					if size > MAX_NAME {
						return Err(Error::Unprocessable(
							"Image layer contains oversized filename".into(),
						));
					}
					let mut data = Vec::new();
					(&mut input)
						.take(size)
						.read_to_end(&mut data)
						.map_err(damaged)?;
					long_name = Some(cstr(&data)?.to_owned());
				}
				// GNU long link target
				b'K' => {
					if size > MAX_NAME {
						return Err(Error::Unprocessable(
							"Image layer contains oversized link target".into(),
						));
					}
					let mut data = Vec::new();
					(&mut input)
						.take(size)
						.read_to_end(&mut data)
						.map_err(damaged)?;
					long_link = Some(cstr(&data)?.to_owned());
				}
				// Reject char device, block device, FIFO (`IM18`).
				b'3' | b'4' | b'6' => {
					return Err(Error::Unprocessable(
						"Image layer contains a forbidden device node or FIFO".into(),
					));
				}
				0 | b'0' | b'1' | b'2' | b'5' => {
					let raw_name = match long_name.take() {
						Some(n) => n,
						None => {
							let name = cstr(&header[..100])?;
							let prefix = if &header[257..262] == b"ustar" {
								cstr(&header[345..500])?
							} else {
								""
							};
							if prefix.is_empty() {
								name.to_owned()
							} else {
								format!("{prefix}/{name}")
							}
						}
					};
					let raw_link = match long_link.take() {
						Some(l) => l,
						None => cstr(&header[157..257])?.to_owned(),
					};
					self.seen_count += 1;
					if self.seen_count > MAX_TAR_ENTRIES {
						return Err(Error::Unprocessable(
							"Image exceeds maximum file entry limit".into(),
						));
					}
					self.record_entry(&raw_name, kind, mode, &raw_link);
					if size > 0 {
						skip_bytes(&mut input, size).map_err(damaged)?;
					}
				}
				_ => {
					if size > 0 {
						skip_bytes(&mut input, size).map_err(damaged)?;
					}
				}
			}
			if padding > 0 {
				skip_bytes(&mut input, padding).map_err(damaged)?;
			}
		}
	}

	fn record_entry(&mut self, raw_name: &str, kind: u8, mode: u64, link_target: &str) {
		let path = normalize_abs_path(raw_name);
		let (parent, base) = split_parent(&path);

		// OCI opaque directory whiteout removes prior entries under `parent`.
		if base == ".wh..wh..opq" {
			let prefix = if parent == "/" {
				"/".to_owned()
			} else {
				format!("{parent}/")
			};
			self.entries.retain(|k, _| !k.starts_with(&prefix));
			return;
		}
		// OCI single-entry whiteout removes `<parent>/<target>` and any descendants.
		if let Some(removed) = base.strip_prefix(".wh.") {
			let target = join_path(parent, removed);
			let subtree = format!("{target}/");
			self.entries
				.retain(|k, _| k != &target && !k.starts_with(&subtree));
			return;
		}

		match kind {
			b'5' => {
				self.entries.insert(path, FsEntry::Dir);
			}
			b'2' => {
				self.entries.insert(
					path,
					FsEntry::Symlink {
						target: link_target.to_owned(),
					},
				);
			}
			b'1' => {
				// Hard link inherits target's executability if already seen, else checks mode.
				let target = normalize_abs_path(link_target);
				let executable = match self.entries.get(&target) {
					Some(FsEntry::File { executable }) => *executable,
					_ => (mode & 0o111) != 0,
				};
				self.entries.insert(path, FsEntry::File { executable });
			}
			_ => {
				let executable = (mode & 0o111) != 0;
				self.entries.insert(path, FsEntry::File { executable });
			}
		}
	}

	/// Resolve symlinks (both intermediate directory symlinks like `/bin -> /usr/bin` and
	/// final file symlinks like `/bin/sh -> dash`) and check whether `path` is an executable file.
	pub fn has_executable(&self, path: &str) -> bool {
		let mut current = normalize_abs_path(path);
		for _ in 0..MAX_SYMLINK_HOPS {
			// First resolve any symlink prefix (e.g. `/bin` -> `/usr/bin` on Debian/Ubuntu usrmerge).
			if let Some(rewritten) = self.resolve_parent_symlink(&current) {
				current = rewritten;
				continue;
			}
			match self.entries.get(&current) {
				Some(FsEntry::File { executable }) => return *executable,
				Some(FsEntry::Symlink { target }) => {
					current = resolve_link_target(&current, target);
				}
				_ => return false,
			}
		}
		false
	}

	fn resolve_parent_symlink(&self, abs: &str) -> Option<String> {
		let parts: Vec<&str> = abs.trim_start_matches('/').split('/').collect();
		if parts.len() < 2 {
			return None;
		}
		let mut prefix = String::new();
		for i in 0..parts.len() - 1 {
			prefix.push('/');
			prefix.push_str(parts[i]);
			if let Some(FsEntry::Symlink { target }) = self.entries.get(&prefix) {
				let resolved_prefix = resolve_link_target(&prefix, target);
				let tail = parts[i + 1..].join("/");
				return Some(join_path(&resolved_prefix, &tail));
			}
		}
		None
	}

	/// Verify compatibility (`/bin/sh` present & executable) and return `has_python`.
	pub fn finish(&self, config: &OciImageConfig) -> Result<bool> {
		config.validate_env()?;
		if !self.has_executable("/bin/sh") {
			return Err(Error::Unprocessable(
				"Image must contain an executable /bin/sh".into(),
			));
		}
		let has_python = config
			.path_dirs()
			.iter()
			.any(|dir| self.has_executable(&join_path(dir, "python3")));
		Ok(has_python)
	}
}

fn read_full_block<R: Read>(input: &mut R, buf: &mut [u8]) -> io::Result<bool> {
	let mut read = 0;
	while read < buf.len() {
		match input.read(&mut buf[read..])? {
			0 if read == 0 => return Ok(false),
			0 => {
				return Err(io::Error::new(
					io::ErrorKind::UnexpectedEof,
					"short tar block",
				));
			}
			n => read += n,
		}
	}
	Ok(true)
}

fn skip_bytes<R: Read>(input: &mut R, size: u64) -> io::Result<()> {
	let copied = io::copy(&mut input.take(size), &mut io::sink())?;
	if copied != size {
		return Err(io::Error::new(
			io::ErrorKind::UnexpectedEof,
			"truncated tar entry",
		));
	}
	Ok(())
}

fn cstr(field: &[u8]) -> Result<&str> {
	let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
	std::str::from_utf8(&field[..end])
		.map_err(|_| Error::Unprocessable("Image layer contains non-UTF-8 filename".into()))
}

fn parse_tar_octal(field: &[u8]) -> Result<u64> {
	let s = cstr(field)?.trim();
	if s.is_empty() {
		return Ok(0);
	}
	u64::from_str_radix(s, 8)
		.map_err(|_| Error::Unprocessable("Image layer contains invalid tar header number".into()))
}

fn parse_tar_size(field: &[u8]) -> Result<u64> {
	// GNU base-256 extension (high bit set) for files > 8 GiB.
	if !field.is_empty() && (field[0] & 0x80) != 0 {
		let mut val = u64::from(field[0] & 0x7f);
		for &b in &field[1..] {
			val = val
				.checked_shl(8)
				.and_then(|v| v.checked_add(u64::from(b)))
				.ok_or_else(|| Error::Unprocessable("Oversized tar entry".into()))?;
		}
		return Ok(val);
	}
	parse_tar_octal(field)
}

fn parse_pax(
	mut records: &[u8],
	long_name: &mut Option<String>,
	long_link: &mut Option<String>,
) -> Result<()> {
	while !records.is_empty() {
		let Some(space) = records.iter().position(|b| *b == b' ') else {
			return Err(Error::Unprocessable("Malformed PAX record".into()));
		};
		let len = std::str::from_utf8(&records[..space])
			.ok()
			.and_then(|s| s.parse::<usize>().ok())
			.filter(|l| *l > space + 1 && *l <= records.len())
			.ok_or_else(|| Error::Unprocessable("Malformed PAX record length".into()))?;
		let body = std::str::from_utf8(&records[space + 1..len - 1])
			.map_err(|_| Error::Unprocessable("Non-UTF-8 PAX record".into()))?;
		if let Some((key, value)) = body.split_once('=') {
			match key {
				"path" => *long_name = Some(value.to_owned()),
				"linkpath" => *long_link = Some(value.to_owned()),
				_ => {}
			}
		}
		records = &records[len..];
	}
	Ok(())
}

fn normalize_abs_path(raw: &str) -> String {
	let mut stack: Vec<&str> = Vec::new();
	for part in raw.split('/') {
		match part {
			"" | "." => {}
			".." => {
				stack.pop();
			}
			other => stack.push(other),
		}
	}
	if stack.is_empty() {
		"/".to_owned()
	} else {
		format!("/{}", stack.join("/"))
	}
}

fn split_parent(abs: &str) -> (&str, &str) {
	match abs.rsplit_once('/') {
		Some(("", name)) => ("/", name),
		Some((dir, name)) => (dir, name),
		None => ("/", abs),
	}
}

fn join_path(dir: &str, child: &str) -> String {
	if dir == "/" {
		normalize_abs_path(child)
	} else {
		normalize_abs_path(&format!("{dir}/{child}"))
	}
}

fn resolve_link_target(link_path: &str, target: &str) -> String {
	if target.starts_with('/') {
		normalize_abs_path(target)
	} else {
		let (parent, _) = split_parent(link_path);
		join_path(parent, target)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use flate2::{Compression, write::GzEncoder};
	use std::io::Write;

	fn tar_entry(name: &str, kind: u8, mode: u32, link: &str, data: &[u8]) -> Vec<u8> {
		let mut hdr = [0u8; 512];
		hdr[..name.len()].copy_from_slice(name.as_bytes());
		let mode_s = format!("{mode:07o}\0");
		hdr[100..108].copy_from_slice(mode_s.as_bytes());
		let size_s = format!("{:011o}\0", data.len());
		hdr[124..136].copy_from_slice(size_s.as_bytes());
		hdr[156] = kind;
		hdr[157..157 + link.len()].copy_from_slice(link.as_bytes());
		hdr[257..263].copy_from_slice(b"ustar\0");
		hdr[263..265].copy_from_slice(b"00");
		hdr[148..156].fill(b' ');
		let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
		let sum_s = format!("{sum:06o}\0 ");
		hdr[148..156].copy_from_slice(sum_s.as_bytes());
		let mut out = hdr.to_vec();
		out.extend_from_slice(data);
		let pad = (512 - (data.len() % 512)) % 512;
		out.resize(out.len() + pad, 0);
		out
	}

	fn gz_tar(entries: &[Vec<u8>]) -> Vec<u8> {
		let mut enc = GzEncoder::new(Vec::new(), Compression::default());
		for e in entries {
			enc.write_all(e).unwrap();
		}
		enc.write_all(&[0u8; 1024]).unwrap();
		enc.finish().unwrap()
	}

	#[test]
	fn detects_usrmerge_bin_sh_and_python3_and_respects_whiteouts() {
		let layer1 = gz_tar(&[
			tar_entry("bin", b'2', 0o777, "usr/bin", b""),
			tar_entry("usr/bin/dash", b'0', 0o755, "", b"#!/bin/sh"),
			tar_entry("usr/bin/sh", b'2', 0o777, "dash", b""),
			tar_entry("usr/bin/python3", b'0', 0o755, "", b"py"),
		]);
		let mut checker = LayerFsChecker::new();
		checker
			.apply_layer(&layer1, LayerCompression::Gzip)
			.unwrap();
		let cfg = OciImageConfig::default();
		assert!(checker.finish(&cfg).unwrap());

		// Whiteout removes python3 in upper layer.
		let layer2 = gz_tar(&[tar_entry("usr/bin/.wh.python3", b'0', 0o644, "", b"")]);
		checker
			.apply_layer(&layer2, LayerCompression::Gzip)
			.unwrap();
		assert!(!checker.finish(&cfg).unwrap());
	}

	#[test]
	fn rejects_missing_bin_sh_device_nodes_and_oversized_env() {
		let no_sh = gz_tar(&[tar_entry("usr/bin/tool", b'0', 0o755, "", b"x")]);
		let mut checker = LayerFsChecker::new();
		checker.apply_layer(&no_sh, LayerCompression::Gzip).unwrap();
		assert!(checker.finish(&OciImageConfig::default()).is_err());

		let dev = gz_tar(&[tar_entry("dev/null", b'3', 0o666, "", b"")]);
		let mut checker2 = LayerFsChecker::new();
		assert!(checker2.apply_layer(&dev, LayerCompression::Gzip).is_err());

		let huge_cfg = OciImageConfig {
			config: Some(OciRuntimeConfig {
				env: vec![format!("BIG={}", "x".repeat(MAX_ENV_BYTES))],
			}),
			..Default::default()
		};
		assert!(huge_cfg.validate_env().is_err());
	}
}
