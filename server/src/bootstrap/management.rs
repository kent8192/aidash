//! Both distributions enter the same command dispatcher.
use super::build::Build;
use crate::{Error, Result};
use std::sync::OnceLock;

pub fn main(build: &'static Build, _server: bool) {
	let run = || -> crate::Result<()> {
		let runtime = tokio::runtime::Builder::new_multi_thread()
			.enable_all()
			.build()?;
		runtime.block_on(super::run(build))
	};
	if let Err(error) = run() {
		if matches!(error, crate::Error::IncompatibleLegacyDatabase(_)) {
			eprintln!("IncompatibleLegacyDatabase: {error}");
		} else {
			eprintln!("{error}");
		}
		std::process::exit(1);
	}
}

static BUILD: OnceLock<&'static Build> = OnceLock::new();
pub fn current() -> &'static Build {
	BUILD.get().copied().unwrap_or(&Build::COMMUNITY)
}
pub(super) fn install(build: &'static Build) -> Result<()> {
	if !std::ptr::eq(*BUILD.get_or_init(|| build), build) {
		return Err(Error::Invalid("Build already installed".into()));
	}
	let mut names = std::collections::HashSet::new();
	if build.tables().any(|table| !names.insert(table.name)) {
		return Err(Error::Invalid(
			"Duplicate database table classification".into(),
		));
	}
	Ok(())
}
