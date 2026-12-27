use super::*;
use host::{Execution, Runsc};
use std::collections::{HashMap, HashSet};

const TICK: Duration = Duration::from_millis(200);
const CLEANUP_BATCH_LIMIT: usize = 64;
const CLEANUP_BATCH_BUDGET: Duration = Duration::from_secs(1);
const CLEANUP_BACKOFF_MAX: Duration = Duration::from_secs(30);
const QUARANTINE_MAX_ENTRIES: usize = 100;
const GC_INTERVAL: Duration = Duration::from_secs(300);
const DEFAULT_TOMBSTONE_RETENTION_SECS: u64 = 7 * 24 * 60 * 60;

type FileId = (u64, i64, i64, u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ownership {
	Owned,
	Foreign,
	LegacyUnknown,
}

pub fn ownership(row: &V) -> Ownership {
	let ns = row.get("native_cleanup_namespace").and_then(V::as_str);
	let rt = row.get("native_cleanup_root").and_then(V::as_str);
	if ns.is_some_and(|v| v != host::namespace()) || rt.is_some_and(|v| v != host::runtime()) {
		return Ownership::Foreign;
	}
	match (ns, rt) {
		(Some(_), Some(_)) => Ownership::Owned,
		_ => Ownership::LegacyUnknown,
	}
}

fn records(dir: &Path) -> Result<Vec<PathBuf>> {
	let Some(entries) = optional(fs::read_dir(dir).map_err(Into::into))? else {
		return Ok(vec![]);
	};
	let mut paths = Vec::new();
	for entry in entries {
		let entry = entry?;
		if entry.file_type()?.is_file() && entry.path().extension().is_some_and(|s| s == "json") {
			paths.push(entry.path())
		}
	}
	paths.sort();
	Ok(paths)
}

fn queue() -> PathBuf {
	root().join("runtime-cleanup")
}

fn quarantine_dir() -> PathBuf {
	root().join("runtime-cleanup-quarantine")
}

fn tombstone_retention() -> Duration {
	let seconds = env::var("AIDASH_GUARD_TOMBSTONE_RETENTION_SECONDS")
		.ok()
		.and_then(|v| v.parse::<u64>().ok())
		.unwrap_or(DEFAULT_TOMBSTONE_RETENTION_SECS);
	Duration::from_secs(seconds)
}

fn file_id(path: &Path) -> Result<FileId> {
	let m = path.symlink_metadata()?;
	Ok((m.ino(), m.mtime(), m.mtime_nsec(), m.len()))
}

fn sync_dir(dir: &Path) -> Result<()> {
	if let Some(f) = optional(File::open(dir).map_err(Into::into))? {
		f.sync_all()?;
	}
	Ok(())
}

pub fn handoff(path: &Path, b: &mut V) -> Result<()> {
	if b["native_cleanup_queued"] == true && b["native_cleanup_owner"] == json!(root()) {
		return Ok(());
	}
	if ownership(b) != Ownership::Owned {
		return Ok(());
	}
	let x = Execution::new(b)?;
	ensure!(b["terminated"] == true, "unproven native cleanup");
	let mut row = b.clone();
	row.as_object_mut()
		.context("cleanup binding")?
		.retain(|k, _| {
			matches!(
				k.as_str(),
				"action"
					| "container_id"
					| "pod_uid" | "area_id"
					| "epoch" | "image"
					| "terminated" | "native_cleanup_root"
					| "native_cleanup_namespace"
					| "sentry_pid" | "sentry_start"
					| "protocol" | "pod_name"
					| "container_name"
			)
		});
	private(&queue())?;
	let target = queue().join(format!("{}.json", x.cid));
	if let Some(old) = optional(load(&target))? {
		ensure!(
			row.as_object()
				.context("cleanup binding")?
				.iter()
				.all(|(k, v)| old.get(k) == Some(v)),
			"cleanup binding changed"
		)
	} else {
		save(&target, &row)?
	}
	sync_dir(&root())?;
	b["native_cleanup_queued"] = json!(true);
	b["native_cleanup_owner"] = json!(root());
	save(path, b)
}

fn runtime_inventory(seconds: u64) -> Result<HashSet<String>> {
	for entry in fs::read_dir(host::runtime())? {
		entry?;
	}
	let ids = String::from_utf8(host::runsc_list(seconds)?)?;
	let mut seen = HashSet::new();
	for id in ids.lines() {
		ensure!(seen.insert(digest(id)?.to_owned()), "ambiguous inventory");
	}
	Ok(seen)
}

fn delete_with_inventory(
	x: &Execution<'_>,
	row: &V,
	inventory: Option<&HashSet<String>>,
	seconds: u64,
) -> Result<()> {
	if row["terminated"] != true {
		return Err(GuardError::CleanupCorrupt(
			"non-terminated cleanup record".into(),
		));
	}
	match ownership(row) {
		Ownership::Owned => {}
		Ownership::Foreign => {
			return Err(GuardError::OwnerMismatch(format!(
				"namespace={:?} root={:?}",
				row.get("native_cleanup_namespace"),
				row.get("native_cleanup_root")
			)));
		}
		Ownership::LegacyUnknown => {
			return Err(GuardError::CleanupCorrupt(
				"missing cleanup ownership metadata".into(),
			));
		}
	}
	let owned_seen;
	let seen = match inventory {
		Some(seen) => seen,
		None => {
			owned_seen = runtime_inventory(seconds)?;
			&owned_seen
		}
	};
	if seen.contains(x.cid) {
		let state = x.validate_with_timeout(seconds)?;
		if state["status"] != "stopped" {
			let pid = number(&state, "pid")?;
			let start = field(row, "sentry_start")?;
			ensure!(
				row["sentry_pid"] == pid
					&& optional(host::identity(pid))?.is_none_or(|(s, z)| s == start && z),
				"native cleanup requires stopped sentry"
			)
		}
		x.runsc_with_timeout(Runsc::Delete, seconds)?;
	}
	Ok(())
}

fn remove_queued(cid: &str) -> Result<()> {
	let target = queue().join(format!("{cid}.json"));
	optional(fs::remove_file(&target).map_err(Into::into))?;
	sync_dir(&queue())
}

pub fn delete_and_dequeue(x: &Execution<'_>, row: &V, seconds: u64) -> Result<()> {
	delete_with_inventory(x, row, None, seconds)?;
	remove_queued(x.cid)
}

pub fn try_delete_queued(x: &Execution<'_>, row: &V, seconds: u64) -> Result<()> {
	if ownership(row) != Ownership::Owned {
		return Ok(());
	}
	delete_and_dequeue(x, row, seconds)
}

#[derive(Debug)]
enum CleanupFailure {
	Busy,
	Foreign(String),
	Corrupt(String),
	Transient(GuardError),
}

fn has_malformed_ownership_type(row: &V) -> bool {
	["native_cleanup_namespace", "native_cleanup_root"]
		.iter()
		.any(|k| row.get(*k).is_some_and(|v| !v.is_null() && !v.is_string()))
}

fn retry_one(
	path: &Path,
	inventory_slot: &mut Option<HashSet<String>>,
) -> std::result::Result<(), CleanupFailure> {
	let row = match load(path) {
		Ok(row) => row,
		Err(e) if e.is_not_found() => return Ok(()),
		// The reader wraps a failed read in a JSON error; only bad content is corrupt.
		Err(GuardError::Json(e)) if !e.is_io() => {
			return Err(CleanupFailure::Corrupt(format!(
				"malformed cleanup JSON: {e}"
			)));
		}
		Err(e) => return Err(CleanupFailure::Transient(e)),
	};
	if !row.is_object() {
		return Err(CleanupFailure::Corrupt(
			"cleanup record is not a JSON object".into(),
		));
	}
	if has_malformed_ownership_type(&row) {
		return Err(CleanupFailure::Corrupt(
			"invalid cleanup ownership field type".into(),
		));
	}
	if ownership(&row) == Ownership::Foreign {
		return Err(CleanupFailure::Foreign(format!(
			"namespace={:?} root={:?}",
			row.get("native_cleanup_namespace"),
			row.get("native_cleanup_root")
		)));
	}
	let x = Execution::new(&row)
		.map_err(|e| CleanupFailure::Corrupt(format!("invalid cleanup binding: {e}")))?;
	if path.file_stem().and_then(|s| s.to_str()) != Some(x.cid) {
		return Err(CleanupFailure::Corrupt("cleanup identity".into()));
	}
	if row["terminated"] != true {
		return Err(CleanupFailure::Corrupt(
			"non-terminated cleanup record".into(),
		));
	}
	if ownership(&row) == Ownership::LegacyUnknown {
		return Err(CleanupFailure::Corrupt(
			"missing cleanup ownership metadata".into(),
		));
	}
	let _container =
		lock(&root().join(format!("{}.container.lock", x.cid)), false).map_err(|e| match e {
			GuardError::Busy => CleanupFailure::Busy,
			other => CleanupFailure::Transient(other),
		})?;
	{
		let _area = lock(&root().join(format!("{}.lock", x.area)), false).map_err(|e| match e {
			GuardError::Busy => CleanupFailure::Busy,
			other => CleanupFailure::Transient(other),
		})?;
		let current = optional(load(&root().join(format!("{}.json", x.area))))
			.map_err(CleanupFailure::Transient)?;
		if let Some(current) = current
			&& current["container_id"] == x.cid
			&& !(current["terminated"] == true && guard::same(&row, &current))
		{
			return Err(CleanupFailure::Corrupt("cleanup execution changed".into()));
		}
	}
	if inventory_slot.is_none() {
		let seen = runtime_inventory(15).map_err(CleanupFailure::Transient)?;
		*inventory_slot = Some(seen);
	}
	let seen = inventory_slot.as_ref().expect("populated above");
	delete_with_inventory(&x, &row, Some(seen), 15).map_err(|e| match e {
		GuardError::OwnerMismatch(msg) | GuardError::ForeignNamespace(msg) => {
			CleanupFailure::Foreign(msg)
		}
		GuardError::CleanupCorrupt(msg) => CleanupFailure::Corrupt(msg),
		other => CleanupFailure::Transient(other),
	})?;
	optional(fs::remove_file(path).map_err(Into::into)).map_err(CleanupFailure::Transient)?;
	sync_dir(&queue()).map_err(CleanupFailure::Transient)?;
	Ok(())
}

fn prune_quarantine(max_entries: usize, retention: Duration) -> Result<()> {
	let dir = quarantine_dir();
	let Some(entries) = optional(fs::read_dir(&dir).map_err(Into::into))? else {
		return Ok(());
	};
	let cutoff = now() - retention.as_secs_f64();
	let mut retained: Vec<(i64, i64, PathBuf)> = Vec::new();
	for entry in entries {
		let entry = entry?;
		let path = entry.path();
		let Ok(meta) = path.symlink_metadata() else {
			continue;
		};
		if !meta.is_file() {
			continue;
		}
		if (meta.mtime() as f64) <= cutoff {
			let _ = fs::remove_file(&path);
			continue;
		}
		retained.push((meta.mtime(), meta.mtime_nsec(), path));
	}
	if retained.len() > max_entries {
		retained.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
		let remove_count = retained.len() - max_entries;
		for (_, _, path) in retained.into_iter().take(remove_count) {
			let _ = fs::remove_file(&path);
		}
	}
	sync_dir(&dir)
}

fn quarantine(path: &Path) -> Result<()> {
	let dir = quarantine_dir();
	private(&dir)?;
	let base = path
		.file_name()
		.and_then(|s| s.to_str())
		.unwrap_or("corrupt.json");
	let mut dest = dir.join(base);
	if dest.try_exists()? {
		let stamp = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap_or_default()
			.as_nanos();
		dest = dir.join(format!("{stamp}-{base}"));
	}
	fs::rename(path, &dest)?;
	// Retention counts from the quarantine, not from when the entry was queued.
	if let Err(err) = File::options()
		.write(true)
		.open(&dest)
		.and_then(|f| f.set_modified(SystemTime::now()))
	{
		eprintln!("quarantined entry keeps its old age: {err}");
	}
	sync_dir(&queue())?;
	prune_quarantine(QUARANTINE_MAX_ENTRIES, tombstone_retention())
}

#[derive(Debug)]
struct RetryState {
	attempts: u32,
	next_at: Instant,
	last_err: Option<String>,
}

/// The entries to try now, longest due first. A new entry is due when it is
/// first seen, and a failed one when its backoff ends, so neither a stream of
/// new entries nor a pile of failing ones can hold the other back.
fn due_entries(
	states: &mut HashMap<PathBuf, RetryState>,
	paths: Vec<PathBuf>,
	now: Instant,
) -> Vec<PathBuf> {
	let present: HashSet<PathBuf> = paths.into_iter().collect();
	states.retain(|path, _| present.contains(path));
	for path in present {
		states.entry(path).or_insert(RetryState {
			attempts: 0,
			next_at: now,
			last_err: None,
		});
	}
	let mut due: Vec<_> = states
		.iter()
		.filter(|(_, state)| state.next_at <= now)
		.map(|(path, state)| (state.next_at, path.clone()))
		.collect();
	due.sort();
	due.into_iter().map(|(_, path)| path).collect()
}

fn backoff_duration(attempts: u32) -> Duration {
	let shift = attempts.saturating_sub(1).min(8);
	TICK.saturating_mul(1u32 << shift).min(CLEANUP_BACKOFF_MAX)
}

fn drain_cleanup_batch(states: &mut HashMap<PathBuf, RetryState>, now_instant: Instant) -> bool {
	let Ok(paths) = records(&queue()) else {
		return false;
	};
	let due = due_entries(states, paths, now_instant);
	let started = Instant::now();
	let mut inventory: Option<HashSet<String>> = None;
	for (processed, path) in due.into_iter().enumerate() {
		if processed >= CLEANUP_BATCH_LIMIT || started.elapsed() >= CLEANUP_BATCH_BUDGET {
			return true;
		}
		match retry_one(&path, &mut inventory) {
			Ok(()) => {
				states.remove(&path);
			}
			Err(CleanupFailure::Busy) => {
				states.insert(
					path,
					RetryState {
						attempts: 1,
						next_at: Instant::now() + TICK,
						last_err: None,
					},
				);
			}
			Err(CleanupFailure::Foreign(reason)) => {
				states.remove(&path);
				eprintln!("removing foreign runtime cleanup entry: {reason}");
				let _ = fs::remove_file(&path);
				let _ = sync_dir(&queue());
			}
			Err(CleanupFailure::Corrupt(reason)) => {
				states.remove(&path);
				eprintln!("quarantining corrupt runtime cleanup entry: {reason}");
				if let Err(err) = quarantine(&path) {
					eprintln!("quarantine failed, removing corrupt entry: {err}");
					let _ = fs::remove_file(&path);
					let _ = sync_dir(&queue());
				}
			}
			Err(CleanupFailure::Transient(err)) => {
				let msg = err.to_string();
				let entry = states.entry(path).or_insert_with(|| RetryState {
					attempts: 0,
					next_at: Instant::now(),
					last_err: None,
				});
				entry.attempts = entry.attempts.saturating_add(1);
				entry.next_at = Instant::now() + backoff_duration(entry.attempts);
				if entry.last_err.as_deref() != Some(msg.as_str()) {
					eprintln!("native runtime cleanup pending: {msg}");
					entry.last_err = Some(msg);
				}
			}
		}
	}
	false
}

fn tombstone_timestamp(path: &Path, record: &V) -> Result<f64> {
	if let Some(ts) = record
		.get("terminated_at")
		.and_then(V::as_f64)
		.filter(|t| t.is_finite())
	{
		return Ok(ts);
	}
	Ok(path.symlink_metadata()?.mtime() as f64)
}

fn sweep_gc() -> Result<()> {
	let retention = tombstone_retention();
	let cutoff = now() - retention.as_secs_f64();
	for path in records(&root())? {
		let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
			continue;
		};
		let Ok(area) = uuid(stem) else {
			continue;
		};
		let Ok(record) = load(&path) else {
			continue;
		};
		if record["terminated"] != true {
			continue;
		}
		if let Some(cid) = record["container_id"].as_str()
			&& digest(cid).is_ok()
			&& queue().join(format!("{cid}.json")).try_exists()?
		{
			continue;
		}
		if tombstone_timestamp(&path, &record)? > cutoff {
			continue;
		}
		let Ok(_area) = lock(&root().join(format!("{area}.lock")), false) else {
			continue;
		};
		let Some(current) = optional(load(&path))? else {
			continue;
		};
		// Until the cleanup is handed off, the tombstone is its only record.
		if !is_settled(&current) {
			continue;
		}
		if let Some(cid) = current["container_id"].as_str()
			&& digest(cid).is_ok()
			&& queue().join(format!("{cid}.json")).try_exists()?
		{
			continue;
		}
		if tombstone_timestamp(&path, &current)? <= cutoff {
			// Unlink only the JSON tombstone; never unlink the flock file.
			optional(fs::remove_file(&path).map_err(Into::into))?;
		}
	}
	prune_quarantine(QUARANTINE_MAX_ENTRIES, retention)?;
	sync_dir(&root())
}

fn is_settled(b: &V) -> bool {
	if b["terminated"] != true {
		return false;
	}
	if ownership(b) != Ownership::Owned {
		return true;
	}
	b["native_cleanup_queued"] == true && b["native_cleanup_owner"] == json!(root())
}

fn inspect(path: &Path, settled: &mut HashMap<PathBuf, FileId>) -> Result<()> {
	let id = match file_id(path) {
		Ok(id) => id,
		Err(e) if e.is_not_found() => {
			settled.remove(path);
			return Ok(());
		}
		Err(e) => return Err(e),
	};
	if settled.get(path) == Some(&id) {
		return Ok(());
	}
	let b = match load(path) {
		Ok(b) => b,
		Err(e) if e.is_not_found() => {
			settled.remove(path);
			return Ok(());
		}
		Err(e) => return Err(e),
	};
	ensure!(
		Some(field(&b, "area_id")?) == path.file_stem().and_then(|s| s.to_str()),
		"area mismatch"
	);
	if evidence::sample(path, &b).is_err() {
		eprintln!("pid counter unavailable")
	}
	let mut request = b.clone();
	if b["terminated"] == true {
		if is_settled(&b) {
			settled.insert(path.to_path_buf(), id);
			return Ok(());
		}
		request["action"] = json!("status")
	} else if host::gone(&b)? || b["deadline"].as_f64().is_some_and(|t| t <= now()) {
		request["action"] = json!("terminate")
	} else {
		return Ok(());
	}
	guard::handle(&request, Some(&b))?;
	if let Ok(new_id) = file_id(path)
		&& let Ok(updated) = load(path)
		&& is_settled(&updated)
	{
		settled.insert(path.to_path_buf(), new_id);
	}
	Ok(())
}

pub fn watch() -> Result<()> {
	private(&root())?;
	let _watch = lock(&root().join("watch.lock"), false)?;
	thread::spawn(|| {
		let mut states = HashMap::new();
		loop {
			let more = drain_cleanup_batch(&mut states, Instant::now());
			if !more {
				thread::sleep(TICK);
			}
		}
	});
	if env::var_os("AIDASH_NODE_CACHE").is_some() {
		let exe = env::current_exe()?;
		thread::spawn(move || {
			loop {
				if run(Command::new(&exe).args(["node-cache", "sweep"]), 300).is_err() {
					eprintln!("node cache sweep pending")
				}
				thread::sleep(Duration::from_secs(30))
			}
		});
	}
	let mut settled: HashMap<PathBuf, FileId> = HashMap::new();
	let mut last_gc: Option<Instant> = None;
	loop {
		let paths = records(&root())?;
		let present: HashSet<&PathBuf> = paths.iter().collect();
		settled.retain(|k, _| present.contains(k));
		for p in &paths {
			if let Err(e) = inspect(p, &mut settled) {
				eprintln!("watchdog could not confirm termination: {e}")
			}
		}
		if last_gc.is_none_or(|t| t.elapsed() >= GC_INTERVAL) {
			if let Err(e) = sweep_gc() {
				eprintln!("guard state sweep pending: {e}")
			}
			last_gc = Some(Instant::now());
		}
		thread::sleep(TICK)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn ownership_classifies_owned_foreign_and_legacy_unknown() {
		let ns = host::namespace();
		let rt = host::runtime();
		assert_eq!(
			ownership(&json!({
				"native_cleanup_namespace": ns,
				"native_cleanup_root": rt,
			})),
			Ownership::Owned
		);
		assert_eq!(
			ownership(&json!({
				"native_cleanup_namespace": "other-sandbox",
				"native_cleanup_root": rt,
			})),
			Ownership::Foreign
		);
		assert_eq!(
			ownership(&json!({
				"native_cleanup_namespace": ns,
				"native_cleanup_root": "/run/other/runsc/k8s.io",
			})),
			Ownership::Foreign
		);
		assert_eq!(ownership(&json!({})), Ownership::LegacyUnknown);
		assert_eq!(
			ownership(&json!({"native_cleanup_namespace": ns})),
			Ownership::LegacyUnknown
		);
	}

	#[test]
	fn backoff_grows_exponentially_and_caps_at_thirty_seconds() {
		assert_eq!(backoff_duration(1), Duration::from_millis(200));
		assert_eq!(backoff_duration(2), Duration::from_millis(400));
		assert_eq!(backoff_duration(3), Duration::from_millis(800));
		assert_eq!(backoff_duration(8), Duration::from_millis(25_600));
		assert_eq!(backoff_duration(9), CLEANUP_BACKOFF_MAX);
		assert_eq!(backoff_duration(100), CLEANUP_BACKOFF_MAX);
	}

	#[test]
	fn due_retries_and_new_entries_take_turns_by_age() {
		let start = Instant::now();
		let path = |name: &str| PathBuf::from(format!("/q/{name}.json"));
		let mut states = HashMap::new();
		let mut queued = vec![path("z-old")];
		assert_eq!(
			due_entries(&mut states, queued.clone(), start),
			[path("z-old")]
		);
		let retry = states.get_mut(&path("z-old")).unwrap();
		retry.attempts = 1;
		retry.next_at = start + TICK;
		// A failed entry waits out its backoff while a new one runs.
		queued.push(path("b-new"));
		assert_eq!(
			due_entries(&mut states, queued.clone(), start + TICK / 2),
			[path("b-new")]
		);
		// More new entries than a batch holds arrive after the backoff ended.
		queued.extend((0..=CLEANUP_BATCH_LIMIT).map(|n| path(&format!("a-{n:03}"))));
		let due = due_entries(&mut states, queued.clone(), start + TICK * 2);
		assert_eq!(due.len(), queued.len());
		assert_eq!(due[..2], [path("b-new"), path("z-old")]);
		// An entry that left the queue is forgotten.
		assert_eq!(due_entries(&mut states, vec![], start + TICK * 2).len(), 0);
		assert!(states.is_empty());
	}

	#[test]
	fn is_settled_treats_unowned_tombstones_as_settled_without_queueing() {
		let ns = host::namespace();
		let rt = host::runtime();
		assert!(!is_settled(&json!({"terminated": false})));
		assert!(is_settled(&json!({
			"terminated": true,
			"native_cleanup_namespace": "other-sandbox",
			"native_cleanup_root": rt,
		})));
		assert!(is_settled(&json!({
			"terminated": true,
		})));
		assert!(!is_settled(&json!({
			"terminated": true,
			"native_cleanup_namespace": ns,
			"native_cleanup_root": rt,
		})));
		assert!(is_settled(&json!({
			"terminated": true,
			"native_cleanup_namespace": ns,
			"native_cleanup_root": rt,
			"native_cleanup_queued": true,
			"native_cleanup_owner": root(),
		})));
	}
}
