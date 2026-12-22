use super::*;
use host::{Execution, Runsc};
use std::collections::{HashMap, HashSet};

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
pub fn handoff(path: &Path, b: &mut V) -> Result<()> {
	if b["native_cleanup_queued"] == true && b["native_cleanup_owner"] == json!(root()) {
		return Ok(());
	}
	let x = Execution::new(b)?;
	ensure!(b["terminated"] == true, "unproven native cleanup");
	let mut row = b.clone();
	row.as_object_mut().unwrap().retain(|k, _| {
		matches!(
			k.as_str(),
			"container_id"
				| "pod_uid" | "area_id"
				| "epoch" | "image"
				| "terminated"
				| "native_cleanup_root"
				| "native_cleanup_namespace"
				| "sentry_pid"
				| "sentry_start"
				| "protocol" | "pod_name"
				| "container_name"
		)
	});
	if row.get("native_cleanup_root").is_none() {
		row["native_cleanup_root"] = json!(host::runtime())
	}
	if row.get("native_cleanup_namespace").is_none() {
		row["native_cleanup_namespace"] = json!(host::namespace())
	}
	private(&queue())?;
	let target = queue().join(format!("{}.json", x.cid));
	if let Some(old) = optional(load(&target))? {
		ensure!(
			row.as_object()
				.unwrap()
				.iter()
				.all(|(k, v)| old.get(k) == Some(v)),
			"cleanup binding changed"
		)
	} else {
		save(&target, &row)?
	}
	File::open(root())?.sync_all()?;
	b["native_cleanup_queued"] = json!(true);
	b["native_cleanup_owner"] = json!(root());
	save(path, b)
}
pub fn delete(x: &Execution<'_>, row: &V) -> Result<()> {
	ensure!(
		row["terminated"] == true
			&& row["native_cleanup_root"] == host::runtime()
			&& row["native_cleanup_namespace"] == host::namespace(),
		"cleanup owner mismatch"
	);
	for entry in fs::read_dir(host::runtime())? {
		entry?;
	}
	let ids = String::from_utf8(x.runsc(Runsc::List)?)?;
	let mut seen = HashSet::new();
	for id in ids.lines() {
		ensure!(seen.insert(digest(id)?), "ambiguous inventory")
	}
	if seen.contains(x.cid) {
		let state = x.validate()?;
		if state["status"] != "stopped" {
			let pid = number(&state, "pid")?;
			let start = field(row, "sentry_start")?;
			ensure!(
				row["sentry_pid"] == pid
					&& optional(host::identity(pid))?.is_none_or(|(s, z)| s == start && z),
				"native cleanup requires stopped sentry"
			)
		}
		x.runsc(Runsc::Delete)?;
	}
	Ok(())
}
fn retry(path: &Path) -> Result<()> {
	let row = load(path)?;
	let x = Execution::new(&row)?;
	ensure!(
		path.file_stem().and_then(|s| s.to_str()) == Some(x.cid),
		"cleanup identity"
	);
	let _container = lock(&root().join(format!("{}.container.lock", x.cid)), false)?;
	{
		let _area = lock(&root().join(format!("{}.lock", x.area)), false)?;
		if let Some(current) = optional(load(&root().join(format!("{}.json", x.area))))?
			&& current["container_id"] == x.cid
		{
			ensure!(
				current["terminated"] == true && guard::same(&row, &current),
				"cleanup execution changed"
			)
		}
	}
	delete(&x, &row)?;
	fs::remove_file(path)?;
	File::open(queue())?.sync_all()?;
	Ok(())
}
type Adopted = HashMap<PathBuf, (u64, i64, i64, u64)>;
fn adopt(path: &Path, adopted: &mut Adopted) -> Result<()> {
	let m = path.symlink_metadata()?;
	let id = (m.ino(), m.mtime(), m.mtime_nsec(), m.len());
	if adopted.get(path) == Some(&id) {
		return Ok(());
	}
	let area = uuid(
		path.file_stem()
			.and_then(|s| s.to_str())
			.context("legacy area")?,
	)?;
	let _area = lock(&root().join(format!("{area}.lock")), true)?;
	let mut b = load(path)?;
	ensure!(b["area_id"] == area, "area mismatch");
	let target = root().join(format!("{area}.json"));
	if b["terminated"] == true || host::gone(&b)? {
		if !target.try_exists()? {
			b["terminated"] = json!(true);
			b["deadline"] = V::Null;
			b["frozen"] = json!(false);
			save(&target, &b)?
		}
		adopted.insert(path.into(), id);
	} else if let Some(current) = optional(load(&target))? {
		if current == b {
			fs::remove_file(path)?
		} else {
			fs::rename(path, path.with_extension("superseded"))?
		}
	} else {
		Execution::new(&b)?.validate()?;
		save(&target, &b)?;
		fs::remove_file(path)?
	}
	Ok(())
}
fn migrate(dir: &Path, adopted: &mut Adopted) -> Result<()> {
	if dir == root() || !dir.is_dir() {
		return Ok(());
	}
	let _lock = lock(&dir.join("migration.lock"), true)?;
	for p in records(dir)? {
		if adopt(&p, adopted).is_err() {
			eprintln!("legacy guard state not yet migrated")
		}
	}
	Ok(())
}
fn inspect(path: &Path) -> Result<()> {
	let b = load(path)?;
	ensure!(
		Some(field(&b, "area_id")?) == path.file_stem().and_then(|s| s.to_str()),
		"area mismatch"
	);
	if evidence::sample(path, &b).is_err() {
		eprintln!("pid counter unavailable")
	}
	let mut request = b.clone();
	if b["terminated"] == true {
		if b["native_cleanup_queued"] == true && b["native_cleanup_owner"] == json!(root()) {
			return Ok(());
		}
		request["action"] = json!("status")
	} else if host::gone(&b)? || b["deadline"].as_f64().is_some_and(|t| t <= now()) {
		request["action"] = json!("terminate")
	} else {
		return Ok(());
	}
	guard::handle(&request, Some(&b))?;
	Ok(())
}
const TICK: Duration = Duration::from_millis(200);
pub fn watch() -> Result<()> {
	private(&root())?;
	let _watch = lock(&root().join("watch.lock"), false)?;
	thread::spawn(|| {
		let mut cursor = PathBuf::new();
		loop {
			if let Ok(paths) = records(&queue())
				&& let Some(p) = paths.iter().find(|p| **p > cursor).or(paths.first())
			{
				cursor = p.clone();
				if retry(p).is_err() {
					eprintln!("native runtime cleanup pending")
				}
			}
			thread::sleep(TICK)
		}
	});
	if let Ok(dir) = env::var("AIDASH_GUARD_LEGACY_STATE")
		&& !dir.is_empty()
	{
		thread::spawn(move || {
			let mut adopted = Adopted::new();
			loop {
				if migrate(Path::new(&dir), &mut adopted).is_err() {
					eprintln!("migration pending")
				}
				thread::sleep(TICK)
			}
		});
	}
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
	loop {
		for p in records(&root())? {
			if inspect(&p).is_err() {
				eprintln!("watchdog could not confirm termination")
			}
		}
		thread::sleep(TICK)
	}
}
