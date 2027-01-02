//! Both distributions enter the same command dispatcher.
use super::build::Build;
use crate::{Error, Result};
use std::sync::OnceLock;

/// Stack of a Tokio thread. A claimed Run can overflow the default of 2 MiB, and the frames of a
/// build without optimization are larger still (#597).
const THREAD_STACK_BYTES: usize = if cfg!(debug_assertions) { 16 } else { 8 } * 1024 * 1024;

pub fn main(build: &'static Build, _server: bool) {
	// Listeners, proxied connections and database connections share one limit on open files. A low
	// soft limit runs it out first (#780).
	if let Err(error) = aidash_runtime::open_files::raise_soft_limit() {
		eprintln!("Warning: the open file limit could not be raised: {error}");
	}
	let run = || -> crate::Result<()> {
		let mut runtime = tokio::runtime::Builder::new_multi_thread();
		runtime.enable_all();
		// The standard library reads the variable itself, for every thread without a size of its own.
		if std::env::var_os("RUST_MIN_STACK").is_none() {
			runtime.thread_stack_size(THREAD_STACK_BYTES);
		}
		runtime.build()?.block_on(super::run(build))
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
