use super::*;
use aidash_runner_protocol::canonical::canonical_json;
use std::collections::HashSet;

fn update<'a>(text: &'a str, hunks: &[&'a str]) -> Result<Vec<u8>> {
	let mut source: Vec<_> = text
		.split_inclusive('\n')
		.map(|line| {
			let body = line
				.strip_suffix("\r\n")
				.or_else(|| line.strip_suffix('\n'))
				.unwrap_or(line);
			(body, &line[body.len()..])
		})
		.collect();
	let default = source
		.iter()
		.map(|p| p.1)
		.find(|s| !s.is_empty())
		.unwrap_or("\n");
	ensure!(!hunks.is_empty(), "missing patch hunk");
	let mut cursor = 0;
	let mut i = 0;
	while i < hunks.len() {
		if let Some(context) = hunks[i].strip_prefix("@@ ") {
			cursor += source[cursor..]
				.iter()
				.position(|p| p.0 == context)
				.context("patch context not found")?
				+ 1;
			i += 1;
		} else if hunks[i] == "@@" {
			i += 1
		} else {
			ensure!(i == 0, "invalid patch hunk")
		}
		let mut old = vec![];
		let mut new = vec![];
		while i < hunks.len() && !hunks[i].starts_with("@@") && hunks[i] != "*** End of File" {
			let line = hunks[i];
			ensure!(
				matches!(line.as_bytes().first(), Some(b' ' | b'+' | b'-')),
				"invalid patch hunk line"
			);
			if !line.starts_with('+') {
				old.push(&line[1..])
			}
			if !line.starts_with('-') {
				new.push(&line[1..])
			}
			i += 1;
		}
		ensure!(!old.is_empty() || !new.is_empty(), "empty patch hunk");
		let eof = hunks.get(i) == Some(&"*** End of File");
		i += usize::from(eof);
		let start = (cursor..=source.len())
			.find(|p| {
				(!eof || p + old.len() == source.len())
					&& source
						.get(*p..p + old.len())
						.is_some_and(|s| s.iter().map(|p| p.0).eq(old.iter().copied()))
			})
			.context("patch hunk not found")?;
		let end = start + old.len();
		let mut replacement: Vec<_> = new
			.iter()
			.enumerate()
			.map(|(k, line)| {
				(
					*line,
					source[start..end]
						.get(k)
						.map(|p| p.1)
						.filter(|s| !s.is_empty())
						.unwrap_or(default),
				)
			})
			.collect();
		if end == source.len()
			&& source.last().is_some_and(|p| p.1.is_empty())
			&& let Some(last) = replacement.last_mut()
		{
			last.1 = "";
			if old.is_empty() {
				source[end - 1].1 = default
			}
		}
		source.splice(start..end, replacement);
		cursor = start + new.len();
	}
	Ok(source
		.into_iter()
		.flat_map(|(line, end)| [line, end])
		.collect::<String>()
		.into_bytes())
}
struct Edit<'a> {
	dir: File,
	name: &'a str,
	temp: Option<Temp>,
	backup: Option<String>,
	published: bool,
}
fn change(root: &File, text: &str, delete_only: bool, dry: bool) -> Result<Value> {
	let lines: Vec<_> = text.lines().collect();
	let ["*** Begin Patch", body @ .., "*** End Patch"] = lines.as_slice() else {
		bail!("invalid patch grammar")
	};
	ensure!(!body.is_empty(), "empty patch");
	let mut edits = vec![];
	let mut seen = HashSet::new();
	let mut paths = vec![];
	let mut i = 0;
	while i < body.len() {
		let (kind, path) = body[i]
			.split_once(" File: ")
			.context("invalid patch header")?;
		ensure!(
			matches!(kind, "*** Add" | "*** Update" | "*** Delete"),
			"invalid patch header"
		);
		ensure!(
			!delete_only || kind == "*** Delete",
			"patch delete_only required"
		);
		validate(path)?;
		ensure!(seen.insert(path), "duplicate patch path");
		paths.push(path);
		i += 1;
		let first = i;
		while i < body.len() && (!body[i].starts_with("*** ") || body[i] == "*** End of File") {
			i += 1
		}
		let lines = &body[first..i];
		let add = kind == "*** Add";
		let (d, name) = match parent(root, path, add && !dry) {
			Err(e) if dry && add && errno(&e) == Some(libc::ENOENT) => {
				ensure!(lines.iter().all(|s| s.starts_with('+')), "invalid add line");
				continue;
			}
			v => v?,
		};
		let old = existing(&d, name)?;
		ensure!(old.is_none() == add, "patch target existence conflict");
		let data = match kind {
			"*** Add" => {
				let mut data = String::new();
				for l in lines {
					data.push_str(l.strip_prefix('+').context("invalid add line")?);
					data.push('\n')
				}
				Some(data.into_bytes())
			}
			"*** Delete" => {
				ensure!(lines.is_empty(), "invalid delete");
				None
			}
			_ => {
				let mut text = String::new();
				file(&d, name)?
					.take(16 * MB + 1)
					.read_to_string(&mut text)?;
				ensure!(text.len() <= 16 << 20, "patch source exceeds limit");
				Some(update(&text, lines)?)
			}
		};
		if !dry {
			let temp = data
				.map(|b| stage(&d, old.unwrap_or(0o644), &b[..]))
				.transpose()?;
			edits.push(Edit {
				dir: d,
				name,
				temp,
				backup: None,
				published: false,
			});
		}
	}
	if edits.len() == 1 && edits[0].temp.is_none() {
		remove(&edits[0].dir, edits[0].name)?;
		edits[0].dir.sync_all()?
	} else {
		let result = (|| -> Result<()> {
			for e in &mut edits {
				if existing(&e.dir, e.name)?.is_some() {
					let backup = random_name();
					at::renameat(&e.dir, e.name, &e.dir, backup.as_str())?;
					e.backup = Some(backup)
				}
				if let Some(t) = &e.temp {
					at::renameat(&e.dir, t.name.as_str(), &e.dir, e.name)?;
					e.published = true
				}
			}
			for e in &edits {
				e.dir.sync_all()?
			}
			Ok(())
		})();
		for e in edits.iter().rev() {
			if result.is_err() {
				if e.published {
					let _ = remove(&e.dir, e.name);
				}
				if let Some(b) = &e.backup {
					at::renameat(&e.dir, b.as_str(), &e.dir, e.name)?
				}
			} else if let Some(b) = &e.backup {
				let _ = remove(&e.dir, b);
			}
		}
		result?;
	}
	Ok(json!({"changed":paths}))
}
/// The Thread wipe count of the latest wipe of this volume, kept as the target of a
/// symlink: recording it takes no data block, so a full volume can still be wiped.
fn fenced(state: &Path) -> Result<u64> {
	match fs::read_link(state.join("wiped")) {
		Ok(count) => count
			.to_str()
			.and_then(|count| count.parse().ok())
			.context("invalid wipe count"),
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
		Err(e) => Err(e.into()),
	}
}
/// Take the receipt lock and record `clears`, the Thread wipe count of the wipe about to
/// run. Hold the lock until the files are gone: [`apply`] takes it too, and refuses a claim
/// made under a lower count. The stored count never goes down.
pub(super) fn fence(state: &Path, clears: u64) -> Result<File> {
	mkdir(state)?;
	let guard = lock(&state.join("patch.lock"))?;
	if clears > fenced(state)? {
		let next = state.join("wiped.next");
		match fs::remove_file(&next) {
			Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
			_ => (),
		}
		std::os::unix::fs::symlink(clears.to_string(), &next)?;
		fs::rename(&next, state.join("wiped"))?;
		File::open(state)?.sync_all()?;
	}
	Ok(guard)
}
pub(super) fn apply(root: &File, state: &Path, q: &Value) -> Result<Value> {
	let run = run_id(q)?;
	let text = string(&q["patch"])?;
	let delete = q["delete_only"] == true;
	if q["dry_run"] == true {
		return change(root, text, delete, true);
	}
	let apply = q["apply"].as_bool().context("invalid patch request")?;
	let claim = uuid::Uuid::parse_str(string(&q["claim_id"])?)?;
	let wire = format!(
		"[{}, {}]",
		canonical_json(&json!(run), true),
		canonical_json(&json!(text), true)
	);
	let digest = format!("{:x}", Sha256::digest(wire));
	mkdir(state)?;
	let _guard = lock(&state.join("patch.lock"))?;
	// Checked before the receipt: what a claim made before a wipe wrote is gone.
	let wiped = fenced(state)?;
	ensure!(wiped <= q["clears"].as_u64().unwrap_or(0), WIPED);
	let receipt = state.join(format!("patch-{claim}.json"));
	if receipt.try_exists()? {
		let previous: Value = serde_json::from_reader(regular(&receipt)?)?;
		ensure!(previous["digest"] == digest, "patch claim conflict");
		// A claim counted for a wipe can be applied before the wipe reaches the volume,
		// so the receipt also says which wipe its files were written after.
		ensure!(previous["wiped"].as_u64().unwrap_or(0) == wiped, WIPED);
		ensure!(!previous["result"].is_null(), INCOMPLETE);
		return Ok(previous["result"].clone());
	}
	ensure!(apply, UNCERTAIN);
	let save = |result: &Value| {
		atomic(
			&receipt,
			0o600,
			json!({"digest":digest,"wiped":wiped,"result":result})
				.to_string()
				.as_bytes(),
		)
	};
	save(&Value::Null)?;
	let result = change(root, text, delete, false)?;
	save(&result)?;
	Ok(result)
}
#[test]
fn endings_and_context() -> Result<()> {
	assert_eq!(
		update(
			"first\r\nlast",
			&["@@ first", "-last", "+a", "+b", "*** End of File"]
		)?,
		b"first\r\na\r\nb"
	);
	assert!(update("a\nb\n", &["@@", "-a", "*** End of File"]).is_err());
	Ok(())
}
