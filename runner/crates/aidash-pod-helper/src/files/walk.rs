use super::*;
use regex::Regex;
use std::{
	collections::HashMap,
	io::{BufRead, BufReader},
};
fn candidate(d: &File, name: &str) -> Result<Option<File>> {
	match file(d, name) {
		Ok(f) => Ok(Some(f)),
		Err(e)
			if e.to_string() == INVALID
				|| matches!(errno(&e), Some(libc::ENOENT | libc::ELOOP | libc::ENXIO)) =>
		{
			Ok(None)
		}
		Err(e) => Err(e),
	}
}
fn glob(s: &str, search: bool) -> Result<Regex> {
	let mut pattern = String::from("(?s)^");
	if !search && !s.trim_end_matches('/').contains('/') {
		pattern.push_str("(?:.*/)?")
	}
	let mut chars = if search { s } else { s.trim_matches('/') }
		.chars()
		.peekable();
	while let Some(c) = chars.next() {
		match c {
			'*' if search => pattern.push_str(".*"),
			'*' if chars.next_if_eq(&'*').is_some() => {
				pattern.push_str(if chars.next_if_eq(&'/').is_some() {
					"(?:.*/)?"
				} else {
					".*"
				})
			}
			'*' => pattern.push_str("[^/]*"),
			'?' => pattern.push_str(if search { "." } else { "[^/]" }),
			'[' if chars.clone().any(|c| c == ']') => {
				pattern.push('[');
				if chars.next_if_eq(&'!').is_some() {
					pattern.push('^')
				}
				while let Some(c) = chars.next() {
					if c == '\\' {
						// The next character itself, never a regex class like `\w`.
						let literal = chars.next_if(|&c| c != ']').unwrap_or(c);
						pattern.push_str(&regex::escape(&literal.to_string()));
						continue;
					}
					pattern.push(c);
					if c == ']' {
						break;
					}
				}
			}
			_ => {
				let c = if !search && c == '\\' {
					chars.next().unwrap_or(c)
				} else {
					c
				};
				pattern.push_str(&regex::escape(&c.to_string()))
			}
		}
	}
	pattern.push_str("\\z");
	Ok(Regex::new(&pattern)?)
}
struct Rule {
	matcher: Regex,
	dir: bool,
	negate: bool,
}
impl Rule {
	fn new(s: &str, negate: bool) -> Result<Self> {
		Ok(Self {
			matcher: glob(s, false)?,
			dir: s.ends_with('/'),
			negate,
		})
	}
	fn matches(&self, path: &str, is_dir: bool) -> bool {
		if !self.dir {
			return self.matcher.is_match(path);
		}
		(is_dir && self.matcher.is_match(path))
			|| path
				.match_indices('/')
				.any(|(i, _)| self.matcher.is_match(&path[..i]))
	}
}
fn strings(v: &Value) -> Result<Vec<&str>> {
	v.as_array()
		.context("invalid manifest patterns")?
		.iter()
		.map(string)
		.collect()
}
fn ignored(
	root: &File,
	path: &str,
	names: &[&str],
	cache: &mut HashMap<String, Vec<Rule>>,
) -> Result<bool> {
	if names.is_empty() {
		return Ok(false);
	}
	let parts: Vec<_> = path.split('/').collect();
	for end in 1..=parts.len() {
		let mut ignored = false;
		for depth in 0..end {
			let key = parts[..depth].join("/");
			if !cache.contains_key(&key) {
				let d = dir(root, if depth == 0 { "." } else { &key }, false)?;
				let mut rules = vec![];
				for name in names {
					let Some(f) = candidate(&d, name)? else {
						continue;
					};
					let mut b = Vec::new();
					f.take(MB + 1).read_to_end(&mut b)?;
					ensure!(b.len() <= MB as usize, "ignore file exceeds limit");
					let Ok(s) = std::str::from_utf8(&b) else {
						continue;
					};
					for mut line in s.lines() {
						while line.ends_with(' ') && !line.ends_with("\\ ") {
							line = &line[..line.len() - 1]
						}
						if line.is_empty() || line.starts_with('#') {
							continue;
						}
						rules.push(Rule::new(
							line.strip_prefix('!').unwrap_or(line),
							line.starts_with('!'),
						)?)
					}
				}
				cache.insert(key.clone(), rules);
			}
			let relative = parts[depth..end].join("/");
			for rule in &cache[&key] {
				if rule.matches(&relative, end < parts.len()) {
					ignored = !rule.negate
				}
			}
		}
		if ignored {
			return Ok(true);
		}
	}
	Ok(false)
}
fn order(p: &str) -> (Vec<&str>, &str) {
	let mut parts = p.split('/').collect::<Vec<_>>();
	let name = parts.pop().unwrap();
	(parts, name)
}
fn budget(start: Instant) -> Result<()> {
	ensure!(
		start.elapsed().as_secs() < 30,
		"file operation exceeded its 30 s time budget"
	);
	Ok(())
}
fn text(f: &mut File, start: Instant) -> Result<bool> {
	let mut b = vec![0; 131076];
	let mut left = 0;
	loop {
		budget(start)?;
		let n = f.read(&mut b[left..])?;
		if n == 0 {
			f.rewind()?;
			return Ok(left == 0);
		}
		let total = n + left;
		let data = &b[..total];
		if data.contains(&0) {
			return Ok(false);
		}
		if let Err(e) = std::str::from_utf8(data) {
			if e.error_len().is_some() {
				return Ok(false);
			}
			let valid = e.valid_up_to();
			left = total - valid;
			b.copy_within(valid..total, 0)
		} else {
			left = 0
		}
	}
}
fn search(root: &File, q: &Value, start: Instant) -> Result<Value> {
	let pattern = string(&q["pattern"])?;
	let limit = number(&q["max_results"])?;
	ensure!(
		pattern.chars().count() <= 4096 && (1..=500).contains(&limit),
		"invalid search request"
	);
	let re = q["regex"]
		.as_bool()
		.context("invalid regex flag")?
		.then(|| fancy_regex::Regex::new(pattern))
		.transpose()?;
	let filter = q["glob"]
		.as_str()
		.filter(|s| !s.is_empty())
		.map(|s| glob(s, true))
		.transpose()?;
	let seconds = if q["seconds"].is_null() {
		u64::MAX
	} else {
		number(&q["seconds"])?
	};
	ensure!(seconds > 0, "invalid search slice");
	let after = &q["after"];
	let mut cursor = "";
	let mut skip = 0;
	if !after.is_null() {
		cursor = string(&after["path"])?;
		validate(cursor)?;
		skip = number(&after["line"])?;
		ensure!(
			after.as_object().is_some_and(|o| o.len() == 2),
			"invalid search position"
		)
	}
	let mut matches = vec![];
	let mut truncated = false;
	let mut scanned = false;
	let mut next = None;
	walk(
		root,
		q["path"].as_str().unwrap_or("."),
		Some(cursor),
		start,
		|path, d, name, link| {
			if link || filter.as_ref().is_some_and(|g| !g.is_match(path)) {
				return Ok(true);
			}
			let skip = if path == cursor { skip } else { 0 };
			if scanned && start.elapsed().as_secs() >= seconds {
				next = Some(json!({"path":path,"line":skip}));
				return Ok(false);
			}
			let Some(mut f) = candidate(d, name)? else {
				return Ok(true);
			};
			if !text(&mut f, start)? {
				return Ok(true);
			}
			let mut reader = BufReader::new(f);
			let mut index = 0;
			let mut buf = vec![];
			loop {
				budget(start)?;
				buf.clear();
				if (&mut reader).take(MB + 1).read_until(b'\n', &mut buf)? == 0 {
					break;
				}
				index += 1;
				if buf.len() > MB as usize && !buf.ends_with(b"\n") {
					truncated = true;
					reader.skip_until(b'\n')?;
					continue;
				}
				if index <= skip {
					continue;
				}
				if scanned && index % 64 == 0 && start.elapsed().as_secs() >= seconds {
					next = Some(json!({"path":path,"line":index-1}));
					return Ok(false);
				}
				scanned = true;
				let line = std::str::from_utf8(&buf)?.trim_end_matches(['\r', '\n']);
				let matched = match &re {
					Some(r) => r.is_match(line)?,
					None => line.contains(pattern),
				};
				if matched {
					if matches.len() as u64 == limit {
						next = Some(json!({"path":path,"line":index-1}));
						return Ok(false);
					}
					let snippet: String = line.chars().take(2000).collect();
					let mut row = json!({"path":path,"line":index,"text":snippet});
					if snippet.len() < line.len() {
						row["truncated"] = json!(true)
					}
					matches.push(row);
				}
			}
			Ok(true)
		},
	)?;
	let mut r = json!({"matches":matches,"truncated":truncated||next.is_some()});
	if let Some(n) = next {
		r["next"] = n
	}
	Ok(r)
}
// Manifest lists direct files first. Search descends in component order.
fn walk(
	root: &File,
	path: &str,
	cursor: Option<&str>,
	start: Instant,
	mut visit: impl FnMut(&str, &File, &str, bool) -> Result<bool>,
) -> Result<()> {
	let mut stack = vec![(path.to_owned(), None)];
	while let Some((path, kind)) = stack.pop() {
		budget(start)?;
		let path = if path.is_empty() { "." } else { &path };
		if path != "." {
			let (d, name) = parent(root, path, false)?;
			let ty = match kind {
				Some(t) => t,
				None => FileType::from_raw_mode(
					at::statat(&d, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode,
				),
			};
			if ty != FileType::Directory {
				ensure!(kind.is_some() || ty == FileType::RegularFile, INVALID);
				if matches!(ty, FileType::RegularFile | FileType::Symlink)
					&& cursor.is_none_or(|c| path.split('/').cmp(c.split('/')).is_ge())
					&& !visit(path, &d, name, ty == FileType::Symlink)?
				{
					break;
				}
				continue;
			}
		}
		let d = dir(root, path, false)?;
		let mut items = vec![];
		for entry in at::Dir::read_from(&d)? {
			let entry = entry?;
			let Ok(name) = entry.file_name().to_str() else {
				continue;
			};
			if matches!(name, "." | "..") {
				continue;
			}
			let child = if path == "." {
				name.to_owned()
			} else {
				format!("{path}/{name}")
			};
			if cursor.is_some_and(|c| {
				child
					.split('/')
					.cmp(c.split('/').take(child.split('/').count()))
					.is_lt()
			}) {
				continue;
			}
			let st = match at::statat(&d, name, AtFlags::SYMLINK_NOFOLLOW) {
				Ok(s) => s,
				Err(Errno::NOENT) => continue,
				Err(e) => return Err(e.into()),
			};
			let ty = FileType::from_raw_mode(st.st_mode);
			items.push((cursor.is_none() && ty == FileType::Directory, child, ty));
		}
		items.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
		stack.extend(items.into_iter().rev().map(|(_, s, t)| (s, Some(t))));
	}
	Ok(())
}
pub(super) fn list(root: &File, root_path: &Path, op: &str, q: &Value) -> Result<Value> {
	let start = Instant::now();
	if op == "search" {
		return search(root, q, start);
	}
	let path = q["root"].as_str().unwrap_or(".");
	let limit = if q["max_files"].is_null() {
		u64::MAX
	} else {
		number(&q["max_files"])?.min(10000)
	};
	ensure!(limit > 0, "invalid max_files");
	let patterns = |v: &Value| {
		strings(v)?
			.into_iter()
			.map(|s| Rule::new(s, false))
			.collect::<Result<Vec<_>>>()
	};
	let include = patterns(&q["include"])?;
	let exclude = patterns(&q["exclude"])?;
	let names = strings(&q["ignore_files"])?;
	for n in &names {
		validate(n)?;
		ensure!(!n.contains('/'), "invalid ignore file")
	}
	let after = q["after"].as_str().unwrap_or("");
	if !after.is_empty() {
		validate(after)?
	}
	let mut files = vec![];
	let mut skipped = vec![];
	let mut truncated = false;
	let mut remaining = 30 << 20;
	let mut cache = HashMap::new();
	let (staged_skills, _) = crate::scratch::load_staged_exclusions(root_path)?;
	let staged_prefixes: Vec<String> = staged_skills
		.into_iter()
		.filter_map(|p| p.to_str().map(str::to_owned))
		.collect();
	let result = walk(root, path, None, start, |path, d, name, link| {
		if staged_prefixes
			.iter()
			.any(|prefix| path == prefix || path.starts_with(&format!("{prefix}/")))
		{
			return Ok(true);
		}
		if !after.is_empty() && order(path) <= order(after) {
			return Ok(true);
		}
		let row = if link {
			json!(path)
		} else {
			if !include.iter().any(|r| r.matches(path, false))
				&& (exclude.iter().any(|r| r.matches(path, false))
					|| ignored(root, path, &names, &mut cache)?)
			{
				return Ok(true);
			}
			if files.len() as u64 >= limit {
				truncated = true;
				return Ok(false);
			}
			let Some(mut f) = candidate(d, name)? else {
				return Ok(true);
			};
			let mut hash = Sha256::new();
			let mut size = 0;
			let mut b = vec![0; 131072];
			loop {
				budget(start)?;
				let n = f.read(&mut b)?;
				if n == 0 {
					break;
				}
				size += n;
				hash.update(&b[..n])
			}
			json!({"path":path,"size":size,"sha256":format!("{:x}",hash.finalize())})
		};
		let bytes = aidash_runner_protocol::canonical::canonical_json(&row, true).len()
			+ if link { 2 } else { 7 };
		if bytes > remaining {
			truncated = true;
			return Ok(false);
		}
		remaining -= bytes;
		if link {
			if (skipped.len() as u64) < limit {
				skipped.push(path.to_owned())
			}
		} else {
			files.push(row)
		}
		Ok(true)
	});
	if let Err(e) = result
		&& !(errno(&e) == Some(libc::ENOENT) && q["missing_ok"] == true && files.is_empty())
	{
		return Err(e);
	}
	skipped.sort();
	Ok(json!({"files":files,"skipped_symlinks":skipped,"truncated":truncated}))
}
