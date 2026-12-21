use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
fn segments(state: &Path) -> Result<Vec<(u64, PathBuf)>> {
	let mut logs = vec![];
	for e in fs::read_dir(state)? {
		let e = e?;
		if let Some(s) = e
			.file_name()
			.to_str()
			.and_then(|s| s.strip_prefix("changes.jsonl.until-"))
			&& let Ok(n) = s.parse()
		{
			logs.push((n, e.path()))
		}
	}
	logs.sort();
	Ok(logs)
}
fn lock(state: &Path, exclusive: bool) -> Result<File> {
	let f = OpenOptions::new()
		.create(true)
		.append(true)
		.custom_flags(libc::O_NOFOLLOW)
		.open(state.join("changes.lock"))?;
	if exclusive {
		f.lock()?
	} else {
		f.lock_shared()?
	}
	Ok(f)
}
pub fn read_chunk(state: &Path, mut offset: u64, size: u64) -> Result<()> {
	use std::io::{Seek, SeekFrom};
	let _lock = lock(state, false)?;
	let mut logs = segments(state)?;
	let path = state.join("changes.jsonl");
	let end = logs.last().map_or(0, |e| e.0)
		+ if path.try_exists()? {
			regular(&path)?.metadata()?.len()
		} else {
			0
		};
	ensure!(
		offset <= end && (1..=262144).contains(&size),
		"invalid log range"
	);
	logs.push((end, path));
	let mut data = vec![];
	for (until, p) in logs {
		if offset < until {
			let mut f = regular(&p)?;
			let start = until - f.metadata()?.len();
			offset = offset.max(start);
			f.seek(SeekFrom::Start(offset - start))?;
			(&mut f).take(size).read_to_end(&mut data)?;
			// Legacy writers could put a whole tree on one line. Advance past it.
			if data.len() == 262144 && !data.contains(&b'\n') {
				use std::io::BufRead;
				let mut tail = io::BufReader::new(f);
				tail.skip_until(b'\n')?;
				offset = start + tail.stream_position()?;
				data.clear();
			}
			break;
		}
	}
	offset += data.len() as u64;
	println!(
		"{}",
		json!({"data":STANDARD.encode(data),"next_offset":offset,"eof":offset>=end})
	);
	Ok(())
}
#[cfg(any(test, target_os = "linux"))]
pub fn event(active: &[(String, String)], changes: Option<Value>) -> Value {
	let mut ops = active.iter().map(|v| &v.0).collect::<Vec<_>>();
	ops.sort();
	let runs = active
		.iter()
		.map(|v| &v.1)
		.collect::<std::collections::BTreeSet<_>>();
	let Some(changes) = changes else {
		return json!({"gap":"inotify overflow","operation_ids":ops});
	};
	let mut result = json!({"operation_ids":ops,"changes":changes});
	if runs.len() == 1 {
		result["run_id"] = json!(runs.first())
	} else {
		result["attribution"] = json!(if runs.is_empty() {
			"unobserved"
		} else {
			"ambiguous"
		});
		result["run_ids"] = json!(runs)
	}
	result
}
#[cfg(any(test, target_os = "linux"))]
pub fn log(state: &Path, mut row: Value) -> Result<()> {
	row["recorded_at"] = json!(now());
	row["pod_uid"] = json!(env::var("AIDASH_POD_UID").ok());
	let binding = state.join("operations/.task-placement");
	if binding.try_exists()? {
		let b: Value = serde_json::from_slice(&read(&binding)?)?;
		for key in ["task_id", "task_generation"] {
			row[key] = b[key].clone()
		}
	}
	if row.to_string().len() >= 262144 {
		row = json!({"gap":"System Change record exceeded the read limit","recorded_at":now(),"pod_uid":row["pod_uid"]})
	}
	let append = || -> Result<()> {
		let _lock = lock(state, true)?;
		let p = state.join("changes.jsonl");
		if p.try_exists()? && regular(&p)?.metadata()?.len() >= 64 << 20 {
			let logs = segments(state)?;
			let end = logs.last().map_or(0, |v| v.0) + p.metadata()?.len();
			fs::rename(&p, state.join(format!("changes.jsonl.until-{end}")))?;
			for (_, old) in logs.iter().rev().skip(2) {
				fs::remove_file(old)?
			}
		}
		let mut f = File::options()
			.append(true)
			.create(true)
			.mode(0o600)
			.custom_flags(libc::O_NOFOLLOW)
			.open(p)?;
		f.write_all(format!("{row}\n").as_bytes())?;
		Ok(())
	};
	match append() {
		Err(e)
			if matches!(
				e.downcast_ref::<io::Error>()
					.and_then(io::Error::raw_os_error),
				Some(libc::EDQUOT | libc::ENOSPC)
			) =>
		{
			fs::remove_file(state.join(".space-reserve"))?;
			append()
		}
		r => r,
	}
}
#[test]
fn attribution_and_gap() -> Result<()> {
	let state = tempfile::tempdir()?;
	let active = [("op".into(), "run".into())];
	log(
		state.path(),
		event(
			&active,
			Some(json!({"added":["etc/new"],"modified":[],"removed":[]})),
		),
	)?;
	log(state.path(), event(&active, None))?;
	let rows = fs::read_to_string(state.path().join("changes.jsonl"))?
		.lines()
		.map(serde_json::from_str::<Value>)
		.collect::<serde_json::Result<Vec<_>>>()?;
	assert_eq!(rows[0]["run_id"], "run");
	assert_eq!(rows[0]["changes"]["added"][0], "etc/new");
	assert_eq!(rows[1]["gap"], "inotify overflow");
	assert_eq!(rows[1]["operation_ids"], json!(["op"]));
	Ok(())
}
