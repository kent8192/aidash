//! Reads what a package archive holds without extracting it: file names, and
//! whether a file is native code by its first bytes. A link or a path that
//! leaves the archive is refused, since the Runner extracts these files later.
use flate2::read::{DeflateDecoder, GzDecoder};
use std::io::{self, Read};

/// The most an archive may unpack to.
const MAX_UNPACKED_BYTES: u64 = 128 * 1024 * 1024;
const MAX_ENTRIES: usize = 20_000;
/// Enough to read the offset of a Windows executable's header.
const HEAD_BYTES: u64 = 64;
const BLOCK: u64 = 512;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Contents {
	pub entries: Vec<String>,
	pub native: bool,
}

struct Reader {
	contents: Contents,
	left: u64,
}

impl Reader {
	fn new() -> Self {
		Self {
			contents: Contents::default(),
			left: MAX_UNPACKED_BYTES,
		}
	}

	fn name(&mut self, name: &str) -> Result<(), String> {
		let safe = !name.is_empty()
			&& !name.contains(['\\', '\0'])
			&& !name.starts_with('/')
			&& name.split('/').all(|part| part != "..");
		if !safe {
			return Err("it holds a path outside the package".into());
		}
		if self.contents.entries.len() >= MAX_ENTRIES {
			return Err("it holds too many files".into());
		}
		self.contents.entries.push(name.to_owned());
		Ok(())
	}

	/// Reads one file of `size` bytes to its end.
	fn file(&mut self, mut input: impl Read, size: u64) -> Result<(), String> {
		if size > self.left {
			return Err("it unpacks to too many bytes".into());
		}
		self.left -= size;
		let mut head = Vec::new();
		let broken = |_| "it is damaged".to_owned();
		let mut read = (&mut input)
			.take(HEAD_BYTES.min(size))
			.read_to_end(&mut head)
			.map_err(broken)? as u64;
		// One byte past the size shows a file longer than it claims.
		read += io::copy(&mut input.take(size - read + 1), &mut io::sink()).map_err(broken)?;
		if read != size {
			return Err("it is damaged".into());
		}
		self.contents.native |= is_native(&head, size);
		Ok(())
	}
}

fn is_native(head: &[u8], size: u64) -> bool {
	const MAGIC: [&[u8]; 7] = [
		b"\x7fELF",
		b"\xfe\xed\xfa\xce",
		b"\xfe\xed\xfa\xcf",
		b"\xce\xfa\xed\xfe",
		b"\xcf\xfa\xed\xfe",
		b"\xca\xfe\xba\xbe",
		b"!<arch>\n",
	];
	MAGIC.iter().any(|magic| head.starts_with(magic))
		|| (head.starts_with(b"MZ")
			&& number(head, 0x3c, 4).is_some_and(|header| header >= HEAD_BYTES && header < size))
}

/// The little-endian number of `len` bytes at `at`.
fn number(bytes: &[u8], at: usize, len: usize) -> Option<u64> {
	let field = bytes.get(at..at.checked_add(len)?)?;
	Some(
		field
			.iter()
			.rev()
			.fold(0, |value, byte| value << 8 | u64::from(*byte)),
	)
}

/// A wheel. The central directory names the files, as Python itself reads them.
pub(super) fn zip(bytes: &[u8]) -> Result<Contents, String> {
	const END: usize = 22;
	const ENTRY: usize = 46;
	const LOCAL: usize = 30;
	let damaged = || "it is not a readable zip file".to_owned();
	let at = |offset: usize, len: usize| {
		number(bytes, offset, len)
			.and_then(|value| usize::try_from(value).ok())
			.ok_or_else(damaged)
	};
	let last = bytes.len().checked_sub(END).ok_or_else(damaged)?;
	let end = (last.saturating_sub(usize::from(u16::MAX))..=last)
		.rev()
		.find(|start| {
			bytes[*start..].starts_with(b"PK\x05\x06")
				&& number(bytes, start + 20, 2)
					.is_some_and(|len| start + END + len as usize == bytes.len())
		})
		.ok_or_else(damaged)?;
	let count = at(end + 10, 2)?;
	let mut entry = at(end + 16, 4)?;
	let mut reader = Reader::new();
	for _ in 0..count {
		if !bytes
			.get(entry..)
			.is_some_and(|rest| rest.starts_with(b"PK\x01\x02"))
		{
			return Err(damaged());
		}
		let flags = at(entry + 8, 2)?;
		let method = at(entry + 10, 2)?;
		let packed = at(entry + 20, 4)?;
		let size = at(entry + 24, 4)? as u64;
		let name_len = at(entry + 28, 2)?;
		let next = entry + ENTRY + name_len + at(entry + 30, 2)? + at(entry + 32, 2)?;
		let mode = at(entry + 38, 4)? >> 16;
		let local = at(entry + 42, 4)?;
		let name = bytes
			.get(entry + ENTRY..entry + ENTRY + name_len)
			.and_then(|name| std::str::from_utf8(name).ok())
			.ok_or_else(damaged)?;
		if flags & 1 != 0 {
			return Err("it is encrypted".into());
		}
		if mode & 0o170_000 == 0o120_000 {
			return Err("it holds a link".into());
		}
		reader.name(name)?;
		if !bytes
			.get(local..)
			.is_some_and(|rest| rest.starts_with(b"PK\x03\x04"))
		{
			return Err(damaged());
		}
		let start = local + LOCAL + at(local + 26, 2)? + at(local + 28, 2)?;
		let data = start
			.checked_add(packed)
			.and_then(|end| bytes.get(start..end))
			.ok_or_else(damaged)?;
		match method {
			0 => reader.file(data, size)?,
			8 => reader.file(DeflateDecoder::new(data), size)?,
			_ => return Err("it uses an unknown compression".into()),
		}
		entry = next;
	}
	Ok(reader.contents)
}

/// The text of a tar header field, up to its first NUL.
fn text(field: &[u8]) -> Result<&str, String> {
	let end = field
		.iter()
		.position(|byte| *byte == 0)
		.unwrap_or(field.len());
	std::str::from_utf8(&field[..end]).map_err(|_| "it holds an unreadable file name".into())
}

/// The `path` a pax header gives the next file. Each record is
/// `<length> <key>=<value>\n`, and the length counts the whole record.
fn pax_path(mut records: &[u8]) -> Result<Option<String>, String> {
	let damaged = || "it is damaged".to_owned();
	let mut path = None;
	while !records.is_empty() {
		let space = records
			.iter()
			.position(|byte| *byte == b' ')
			.ok_or_else(damaged)?;
		let len = std::str::from_utf8(&records[..space])
			.ok()
			.and_then(|len| len.parse::<usize>().ok())
			.filter(|len| *len > space + 1 && *len <= records.len())
			.ok_or_else(damaged)?;
		let record = std::str::from_utf8(&records[space + 1..len - 1]).map_err(|_| damaged())?;
		match record.split_once('=').ok_or_else(damaged)? {
			("path", value) => path = Some(value.to_owned()),
			// Another size would move every file after it.
			("size", _) => return Err("it holds a file too large to read".into()),
			_ => {}
		}
		records = &records[len..];
	}
	Ok(path)
}

/// An npm package.
pub(super) fn tar_gz(bytes: &[u8]) -> Result<Contents, String> {
	const MAX_NAME: u64 = 64 * 1024;
	let damaged = |_| "it is not a readable .tgz file".to_owned();
	let mut input = GzDecoder::new(bytes).take(MAX_UNPACKED_BYTES * 2);
	let mut reader = Reader::new();
	let mut long_name: Option<String> = None;
	loop {
		let mut header = [0_u8; BLOCK as usize];
		input.read_exact(&mut header).map_err(damaged)?;
		if header.iter().all(|byte| *byte == 0) {
			return Ok(reader.contents);
		}
		let size = u64::from_str_radix(text(&header[124..136])?.trim(), 8)
			.map_err(|_| "it is damaged".to_owned())?;
		let padding = size.next_multiple_of(BLOCK) - size;
		match header[156] {
			// A longer name for the next file, by pax or by GNU tar.
			kind @ (b'x' | b'L') => {
				if size > MAX_NAME {
					return Err("it holds an unreadable file name".into());
				}
				let mut data = Vec::new();
				(&mut input)
					.take(size)
					.read_to_end(&mut data)
					.map_err(damaged)?;
				if kind == b'x' {
					long_name = pax_path(&data)?.or(long_name);
				} else {
					long_name = Some(text(&data)?.to_owned());
				}
			}
			b'g' => {
				io::copy(&mut (&mut input).take(size), &mut io::sink()).map_err(damaged)?;
			}
			kind @ (0 | b'0' | b'5') => {
				let name = match long_name.take() {
					Some(name) => name,
					None => {
						let name = text(&header[..100])?;
						let prefix = if &header[257..262] == b"ustar" {
							text(&header[345..500])?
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
				reader.name(&name)?;
				if kind != b'5' {
					reader.file((&mut input).take(size), size)?;
				} else if size != 0 {
					return Err("it is damaged".into());
				}
			}
			b'1' | b'2' => return Err("it holds a link".into()),
			_ => return Err("it holds something other than files".into()),
		}
		io::copy(&mut (&mut input).take(padding), &mut io::sink()).map_err(damaged)?;
	}
}
