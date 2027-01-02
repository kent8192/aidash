//! Token and prompt-cache usage collection for ACP turns (ADR 0298).
//!
//! Primary source for Antigravity (`agy`): delta over newly appended lines in
//! `$HOME/.gemini/antigravity-cli/brain/<conv-id>/.system_generated/logs/transcript.jsonl`.
//! Fallback source: ACP `session/prompt` response `_meta` usage payloads.

use std::{
	collections::HashMap,
	fs,
	io::{BufRead, BufReader, Read, Seek, SeekFrom},
	path::{Path, PathBuf},
};

use aidash_runner_protocol::job::AcpTurnUsage;
use rustix::fs::{Mode, OFlags};
use serde_json::{Map, Value};

use crate::beneath::{DIRECTORY, open_file};

/// Maximum newly appended bytes read from one `transcript.jsonl` file per turn.
const MAX_TRANSCRIPT_DELTA_BYTES: u64 = 64 << 20;

/// Byte offsets of existing `transcript.jsonl` files captured right before a turn starts.
#[derive(Debug, Default)]
pub struct TranscriptSnapshot {
	home: PathBuf,
	offsets: HashMap<PathBuf, u64>,
}

impl TranscriptSnapshot {
	/// Record the current end offset of every `transcript.jsonl` under
	/// `<home>/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript.jsonl`.
	pub fn capture(home: &Path) -> Self {
		let mut offsets = HashMap::new();
		for path in find_transcript_files(home) {
			if let Ok(meta) = fs::symlink_metadata(&path)
				&& meta.is_file()
			{
				offsets.insert(path, meta.len());
			}
		}
		Self {
			home: home.to_path_buf(),
			offsets,
		}
	}

	/// Sum token usage across all JSONL lines appended since [`Self::capture`].
	/// Returns `None` when no newly appended lines contain token usage fields.
	pub fn collect_delta(&self) -> Option<AcpTurnUsage> {
		let mut total: Option<AcpTurnUsage> = None;
		for path in find_transcript_files(&self.home) {
			let Some(parent) = path.parent() else {
				continue;
			};
			let Some(name) = path.file_name() else {
				continue;
			};
			let Ok(dir_fd) = rustix::fs::open(parent, DIRECTORY, Mode::empty()) else {
				continue;
			};
			let Ok(mut file) = open_file(&dir_fd, name, OFlags::RDONLY) else {
				continue;
			};
			let Ok(meta) = file.metadata() else {
				continue;
			};
			let file_len = meta.len();
			let start_offset = self
				.offsets
				.get(&path)
				.copied()
				.filter(|&offset| offset <= file_len)
				.unwrap_or(0);
			if file_len <= start_offset {
				continue;
			}
			if file.seek(SeekFrom::Start(start_offset)).is_err() {
				continue;
			}
			let mut reader = BufReader::new(file.take(MAX_TRANSCRIPT_DELTA_BYTES));
			let mut line = String::new();
			loop {
				line.clear();
				match reader.read_line(&mut line) {
					Ok(0) => break,
					Ok(_) => {
						let trimmed = line.trim();
						if trimmed.is_empty() {
							continue;
						}
						if let Ok(value) = serde_json::from_str::<Value>(trimmed)
							&& let Some(delta) = extract_usage_from_value(&value)
						{
							add_usage(&mut total, delta);
						}
					}
					Err(_) => break,
				}
			}
		}
		total
	}
}

/// Find `transcript.jsonl` files beneath `<home>/.gemini/antigravity-cli/brain` without
/// following symlinks at any directory component.
fn find_transcript_files(home: &Path) -> Vec<PathBuf> {
	let brain = home.join(".gemini/antigravity-cli/brain");
	let Ok(brain_meta) = fs::symlink_metadata(&brain) else {
		return Vec::new();
	};
	if !brain_meta.is_dir() {
		return Vec::new();
	}
	let Ok(entries) = fs::read_dir(&brain) else {
		return Vec::new();
	};
	let mut files = Vec::new();
	for entry in entries.flatten() {
		let Ok(ft) = entry.file_type() else {
			continue;
		};
		if !ft.is_dir() {
			continue;
		}
		let conv_dir = entry.path();
		let sysgen = conv_dir.join(".system_generated");
		if !fs::symlink_metadata(&sysgen).is_ok_and(|m| m.is_dir()) {
			continue;
		}
		let logs = sysgen.join("logs");
		if !fs::symlink_metadata(&logs).is_ok_and(|m| m.is_dir()) {
			continue;
		}
		let transcript = logs.join("transcript.jsonl");
		if fs::symlink_metadata(&transcript).is_ok_and(|m| m.is_file()) {
			files.push(transcript);
		}
	}
	files.sort();
	files
}

/// Accumulate `delta` into `total` using saturating arithmetic.
pub fn add_usage(total: &mut Option<AcpTurnUsage>, delta: AcpTurnUsage) {
	let entry = total.get_or_insert_with(AcpTurnUsage::default);
	entry.input_tokens = entry.input_tokens.saturating_add(delta.input_tokens);
	entry.cache_read_tokens = entry
		.cache_read_tokens
		.saturating_add(delta.cache_read_tokens);
	entry.cache_write_tokens = entry
		.cache_write_tokens
		.saturating_add(delta.cache_write_tokens);
	entry.output_tokens = entry.output_tokens.saturating_add(delta.output_tokens);
	entry.thinking_tokens = entry.thinking_tokens.saturating_add(delta.thinking_tokens);
}

fn u64_field(obj: &Map<String, Value>, names: &[&str]) -> Option<u64> {
	names.iter().find_map(|name| obj.get(*name)?.as_u64())
}

/// Extract token usage from a JSON object (either top-level fields or nested `usage` /
/// `turnUsage` / `antigravity.turnUsage` object).
pub fn extract_usage_from_value(value: &Value) -> Option<AcpTurnUsage> {
	let obj = value.as_object()?;
	extract_usage_from_object(obj)
		.or_else(|| {
			obj.get("usage")
				.and_then(Value::as_object)
				.and_then(extract_usage_from_object)
		})
		.or_else(|| {
			obj.get("turnUsage")
				.and_then(Value::as_object)
				.and_then(extract_usage_from_object)
		})
		.or_else(|| {
			obj.get("antigravity")
				.and_then(Value::as_object)
				.and_then(|ag| ag.get("turnUsage").or_else(|| ag.get("usage")))
				.and_then(Value::as_object)
				.and_then(extract_usage_from_object)
		})
}

/// Extract token usage from an ACP `_meta` map.
pub fn extract_usage_from_meta(meta: &Map<String, Value>) -> Option<AcpTurnUsage> {
	extract_usage_from_object(meta)
		.or_else(|| {
			meta.get("usage")
				.and_then(Value::as_object)
				.and_then(extract_usage_from_object)
		})
		.or_else(|| {
			meta.get("turnUsage")
				.and_then(Value::as_object)
				.and_then(extract_usage_from_object)
		})
		.or_else(|| {
			meta.get("antigravity")
				.and_then(Value::as_object)
				.and_then(|ag| ag.get("turnUsage").or_else(|| ag.get("usage")))
				.and_then(Value::as_object)
				.and_then(extract_usage_from_object)
		})
}

fn extract_usage_from_object(obj: &Map<String, Value>) -> Option<AcpTurnUsage> {
	let input = u64_field(obj, &["input_tokens", "inputTokens"]);
	let cache_read = u64_field(
		obj,
		&[
			"cache_read_tokens",
			"cacheReadTokens",
			"cached_read_tokens",
			"cachedReadTokens",
			"cache_read_input_tokens",
			"cached_input_tokens",
		],
	);
	let cache_write = u64_field(
		obj,
		&[
			"cache_write_tokens",
			"cacheWriteTokens",
			"cached_write_tokens",
			"cachedWriteTokens",
			"cache_creation_input_tokens",
		],
	);
	let output = u64_field(obj, &["output_tokens", "outputTokens"]);
	let thinking = u64_field(
		obj,
		&[
			"thinking_tokens",
			"thinkingTokens",
			"thought_tokens",
			"thoughtTokens",
			"reasoning_tokens",
			"reasoningTokens",
		],
	);
	if input.is_none()
		&& cache_read.is_none()
		&& cache_write.is_none()
		&& output.is_none()
		&& thinking.is_none()
	{
		return None;
	}
	Some(AcpTurnUsage {
		input_tokens: input.unwrap_or(0),
		cache_read_tokens: cache_read.unwrap_or(0),
		cache_write_tokens: cache_write.unwrap_or(0),
		output_tokens: output.unwrap_or(0),
		thinking_tokens: thinking.unwrap_or(0),
	})
}

#[cfg(test)]
mod tests {
	use std::io::Write;
	use std::os::unix::fs::symlink;

	use serde_json::json;

	use super::*;

	#[test]
	fn transcript_snapshot_sums_only_newly_appended_lines_and_ignores_symlinks() {
		let home = tempfile::tempdir().unwrap();
		let logs = home
			.path()
			.join(".gemini/antigravity-cli/brain/conv-1/.system_generated/logs");
		fs::create_dir_all(&logs).unwrap();
		let transcript = logs.join("transcript.jsonl");
		// Prior turn line that must be excluded from this turn's delta.
		fs::write(
			&transcript,
			format!(
				"{}\n",
				json!({"input_tokens": 9999, "cache_read_tokens": 5000, "output_tokens": 888})
			),
		)
		.unwrap();

		let snapshot = TranscriptSnapshot::capture(home.path());
		assert_eq!(snapshot.collect_delta(), None);

		// Append two lines in conv-1 and create a new conv-2 transcript.
		let mut file = fs::OpenOptions::new()
			.append(true)
			.open(&transcript)
			.unwrap();
		writeln!(
			file,
			"{}",
			json!({"step_index": 1, "input_tokens": 1200, "cache_read_tokens": 300, "output_tokens": 150, "thinking_tokens": 40})
		)
		.unwrap();
		writeln!(file, "not valid json line").unwrap();
		writeln!(
			file,
			"{}",
			json!({"step_index": 2, "input_tokens": 800, "cache_write_tokens": 250, "output_tokens": 50})
		)
		.unwrap();

		let logs2 = home
			.path()
			.join(".gemini/antigravity-cli/brain/conv-2/.system_generated/logs");
		fs::create_dir_all(&logs2).unwrap();
		fs::write(
			logs2.join("transcript.jsonl"),
			format!(
				"{}\n",
				json!({"input_tokens": 100, "cache_read_tokens": 20, "output_tokens": 10})
			),
		)
		.unwrap();

		// Symlinked conversation directory must be ignored.
		let outside = tempfile::tempdir().unwrap();
		let outside_logs = outside.path().join(".system_generated/logs");
		fs::create_dir_all(&outside_logs).unwrap();
		fs::write(
			outside_logs.join("transcript.jsonl"),
			format!(
				"{}\n",
				json!({"input_tokens": 77777, "output_tokens": 77777})
			),
		)
		.unwrap();
		symlink(
			outside.path(),
			home.path().join(".gemini/antigravity-cli/brain/conv-link"),
		)
		.unwrap();

		assert_eq!(
			snapshot.collect_delta(),
			Some(AcpTurnUsage {
				input_tokens: 2100,
				cache_read_tokens: 320,
				cache_write_tokens: 250,
				output_tokens: 210,
				thinking_tokens: 40,
			})
		);
	}
}
