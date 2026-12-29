//! Whether an uploaded file is text, a document that only the sandboxed parser may open, or
//! neither. The bytes decide, never the declared type or the name.
#[cfg(test)]
mod tests;

/// How a committed original becomes readable, decided by its content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readability {
	/// Agents read the original itself, with no Pod and no second copy.
	Text,
	/// Only the sandboxed parser may open it.
	Parser,
	Unsupported,
}

/// An Excel file is a ZIP archive. Plain text may well begin with "PK".
const ZIP_MAGIC: &[u8] = b"PK\x03\x04";

pub fn readability(bytes: &[u8]) -> Readability {
	if bytes.starts_with(b"%PDF-") || bytes.starts_with(ZIP_MAGIC) {
		Readability::Parser
	} else if !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok() {
		Readability::Text
	} else {
		Readability::Unsupported
	}
}

/// Decides [`Readability`] from an original read in parts, so a large file is
/// never held whole (#1168). The first part decides a parser file by its magic
/// bytes; text must be UTF-8 without NUL across every part.
#[derive(Debug, Default)]
pub struct ReadabilityCheck {
	started: bool,
	decided: Option<Readability>,
	/// The bytes of a UTF-8 character a part boundary cut.
	tail: Vec<u8>,
}

impl ReadabilityCheck {
	/// Feed the next part; `Some` once the answer no longer depends on the rest.
	pub fn feed(&mut self, part: &[u8]) -> Option<Readability> {
		if self.decided.is_some() {
			return self.decided;
		}
		if !self.started {
			self.started = true;
			if part.starts_with(b"%PDF-") || part.starts_with(ZIP_MAGIC) {
				self.decided = Some(Readability::Parser);
				return self.decided;
			}
		}
		if part.contains(&0) {
			self.decided = Some(Readability::Unsupported);
			return self.decided;
		}
		let mut bytes = std::mem::take(&mut self.tail);
		bytes.extend_from_slice(part);
		match std::str::from_utf8(&bytes) {
			Ok(_) => {}
			Err(error) if error.error_len().is_none() => {
				self.tail = bytes[error.valid_up_to()..].to_vec();
			}
			Err(_) => self.decided = Some(Readability::Unsupported),
		}
		self.decided
	}

	/// The answer once every part was fed.
	pub fn finish(self) -> Readability {
		self.decided.unwrap_or(if self.tail.is_empty() {
			Readability::Text
		} else {
			Readability::Unsupported
		})
	}
}

/// The type recorded for a file that arrived without a declared one.
pub fn sniffed_media_type(bytes: &[u8]) -> &'static str {
	if bytes.starts_with(b"%PDF-") {
		"application/pdf"
	} else if bytes.starts_with(ZIP_MAGIC) {
		"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
	} else {
		"text/plain"
	}
}
