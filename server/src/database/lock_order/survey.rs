//! Tests stop at the first lock out of order, which hides the ones behind it.
//!
//! With `AIDASH_LOCK_ORDER_SURVEY=<file>`, a test run writes each such lock to
//! that file and goes on, so one run lists them all. Nothing passes this way:
//! run the tests again without the variable to prove the order. Integration
//! tests use the library as a debug build, and a release build has none of this.
use super::{History, LockResource};
use std::{
	collections::BTreeSet,
	io::Write as _,
	sync::{LazyLock, Mutex},
};

static FILE: LazyLock<Option<Mutex<std::fs::File>>> = LazyLock::new(|| {
	let path = std::env::var_os("AIDASH_LOCK_ORDER_SURVEY")?;
	let file = std::fs::OpenOptions::new()
		.create(true)
		.append(true)
		.open(path)
		.expect("the survey file opens");
	Some(Mutex::new(file))
});
static SEEN: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Note a lock out of order with all that is held, and whether to go on.
pub(super) fn note(wanted: LockResource, history: &History) -> bool {
	let Some(file) = &*FILE else {
		return false;
	};
	let trace = std::backtrace::Backtrace::force_capture().to_string();
	let frames: Vec<_> = trace
		.lines()
		.map(str::trim)
		.filter(|line| line.contains("aidash_server::") && !line.contains("lock_order"))
		.take(14)
		.collect();
	let thread = std::thread::current();
	let entry = format!(
		"{wanted:?} after {:?} in {}\n  {}\n",
		history
			.held
			.keys()
			.filter(|key| !history.created.contains(*key))
			.map(|(resource, _)| *resource)
			.collect::<BTreeSet<_>>(),
		thread.name().unwrap_or("unnamed"),
		frames.join("\n  ")
	);
	if SEEN.lock().unwrap().insert(entry.clone()) {
		file.lock().unwrap().write_all(entry.as_bytes()).unwrap();
	}
	true
}
