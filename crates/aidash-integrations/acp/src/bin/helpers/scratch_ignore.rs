//! Scratch checkpoint writers share the same selection rules (ADR 0295).
//! Readers always verify and restore the exact saved tree.
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::{
	io::{self, Read},
	path::Path,
};

const FILE: &str = ".archiveignore";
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
pub struct ScratchIgnore(Option<Gitignore>);

impl ScratchIgnore {
	/// Open a regular file relative to the caller's root handle without following links.
	pub fn load<R: Read>(open: impl FnOnce(&str) -> io::Result<R>) -> io::Result<Self> {
		let mut builder = GitignoreBuilder::new(".");
		builder.allow_unclosed_class(false);
		for pattern in DEFAULTS {
			builder.add_line(None, pattern).map_err(io::Error::other)?;
		}
		match open(FILE) {
			Err(error) if error.kind() == io::ErrorKind::NotFound => {}
			Err(error) => return Err(error),
			Ok(file) => {
				let mut text = String::new();
				if file.take(MAX_BYTES + 1).read_to_string(&mut text)? > MAX_BYTES as usize {
					return Err(io::Error::new(
						io::ErrorKind::InvalidData,
						".archiveignore exceeds 64 KiB",
					));
				}
				for (index, line) in text.lines().enumerate() {
					builder.add_line(None, line).map_err(|_| {
						io::Error::new(
							io::ErrorKind::InvalidData,
							format!("invalid .archiveignore pattern on line {}", index + 1),
						)
					})?;
				}
			}
		}
		Ok(Self(Some(builder.build().map_err(io::Error::other)?)))
	}

	/// Prune excluded directories before walking them. Always retain the root rules.
	pub fn excludes(&self, relative: &Path, is_dir: bool) -> bool {
		relative != Path::new(FILE)
			&& self
				.0
				.as_ref()
				.is_some_and(|rules| rules.matched(relative, is_dir).is_ignore())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn checkpoint_defaults_and_root_overrides() {
		let defaults = ScratchIgnore::load(|_| Ok(io::empty())).unwrap();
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
		let selected = ScratchIgnore::load(|_| Ok(&b"*\n!/env/\n"[..])).unwrap();
		assert!(!selected.excludes(Path::new("env"), true));
		assert!(!selected.excludes(Path::new(FILE), false));
		assert!(selected.excludes(Path::new("child/.archiveignore"), false));
		assert!(ScratchIgnore::load(|_| Ok(&b"[bad"[..])).is_err());
	}
}
