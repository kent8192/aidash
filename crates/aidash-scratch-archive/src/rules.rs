//! Which files a Scratch checkpoint leaves out. Readers ignore the rules: they
//! always restore the exact saved tree.
use crate::ArchiveError;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use rustix::io::Errno;
use std::{
	io::{self, Read},
	path::Path,
};

/// The only rule file, at the root of the Scratch Space.
pub const RULES_FILE: &str = ".archiveignore";
const MAX_BYTES: u64 = 64 * 1024;
const DEFAULTS: &[&str] = &[
	"/env/",
	"node_modules/",
	".venv/",
	"__pycache__/",
	".pytest_cache/",
	".mypy_cache/",
	".ruff_cache/",
	".tox/",
	".gradle/",
	".cargo/registry/",
];

#[derive(Default)]
pub struct Rules(Option<Gitignore>);

impl Rules {
	/// Read the rules after the defaults. `open` must not follow links.
	pub fn load<R: Read>(open: impl FnOnce(&str) -> io::Result<R>) -> Result<Self, ArchiveError> {
		let invalid = |line| ArchiveError::InvalidRules { line };
		let mut builder = GitignoreBuilder::new(".");
		builder.allow_unclosed_class(false);
		for pattern in DEFAULTS {
			builder.add_line(None, pattern).map_err(io::Error::other)?;
		}
		match open(RULES_FILE) {
			Err(error) if error.kind() == io::ErrorKind::NotFound => {}
			// A link, a directory, an unreadable file or anything else that is no file of rules.
			Err(error)
				if matches!(
					error.kind(),
					io::ErrorKind::InvalidInput | io::ErrorKind::PermissionDenied
				) || matches!(
					Errno::from_io_error(&error),
					Some(Errno::LOOP | Errno::ACCESS | Errno::PERM)
				) =>
			{
				return Err(invalid(None));
			}
			Err(error) => return Err(error.into()),
			Ok(file) => {
				let mut text = Vec::new();
				if file.take(MAX_BYTES + 1).read_to_end(&mut text)? > MAX_BYTES as usize {
					return Err(invalid(None));
				}
				for (line, pattern) in (1..).zip(text.split(|byte| *byte == b'\n')) {
					std::str::from_utf8(pattern)
						.ok()
						.and_then(|pattern| {
							let pattern = pattern.strip_suffix('\r').unwrap_or(pattern);
							builder.add_line(None, pattern).ok()
						})
						.ok_or_else(|| invalid(Some(line)))?;
				}
			}
		}
		Ok(Self(Some(builder.build().map_err(io::Error::other)?)))
	}

	/// Prune excluded directories before walking them. Always retain the root rules.
	pub fn excludes(&self, relative: &Path, is_dir: bool) -> bool {
		relative != Path::new(RULES_FILE)
			&& self
				.0
				.as_ref()
				.is_some_and(|rules| rules.matched(relative, is_dir).is_ignore())
	}
}
