//! Evidence collected by Aidash independently of the working model's transcript.

use crate::deliverable::OutsideVersion;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

const LIST_LIMIT: usize = 100;
const BLOCK_BYTES: usize = 16 * 1024;
pub const OUTPUT_EDGE_BYTES: usize = 8 * 1024;

#[derive(Debug, Serialize)]
pub struct PublishedFile {
	pub path: String,
	pub bytes: u64,
	pub version: i64,
	pub digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PublishAttempt {
	pub destination: String,
	pub at: DateTime<Utc>,
	pub failure: Option<PublishFailure>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PublishFailure {
	pub code: String,
	pub message: String,
}

#[derive(Debug, Serialize)]
pub struct Attachment {
	pub name: String,
	pub bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct CommandResult {
	pub command: String,
	pub exit_code: Option<i64>,
	pub output: String,
	/// The head/tail boundary, in bytes, when Aidash omitted output between them.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub cut_after_bytes: Option<usize>,
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub runner_output_incomplete: bool,
}

#[derive(Default)]
pub struct Evidence {
	pub files: Vec<PublishedFile>,
	pub publishes: Vec<PublishAttempt>,
	pub attachments: Vec<Attachment>,
	pub outside_versions: Vec<OutsideVersion>,
	/// Results aligned with the Goal's named commands, including missing calls.
	pub commands: Vec<(String, Option<CommandResult>)>,
}

impl Evidence {
	pub fn unresolved_publish(&self) -> Option<String> {
		let mut seen = BTreeSet::new();
		self.publishes.iter().find_map(|attempt| {
			if !seen.insert(&attempt.destination) {
				return None;
			}
			attempt.failure.as_ref().map(|failure| {
				format!(
					"Publish to {:?} failed ({}): {}. Publish again to the same destination.",
					attempt.destination, failure.code, failure.message
				)
			})
		})
	}

	pub fn veto(&self) -> Option<String> {
		self.unresolved_publish()
			.or_else(|| {
				self.commands
					.iter()
					.find_map(|(span, result)| match result {
						None => Some(format!(
							"Required shell command `{span}` did not run. Run it and check its output."
						)),
						Some(result) => match result.exit_code {
							Some(0) => None,
							Some(code) => Some(format!(
								"The newest run of `{span}` exited with code {code}. Fix the failure and rerun it."
							)),
							None => Some(format!(
								"The newest run of `{span}` has no confirmed exit code. Wait for it or rerun it."
							)),
						},
					})
			})
			.map(|reason| reason.chars().take(super::MAX_REASON_CHARACTERS).collect())
	}

	pub fn command_block(&self) -> Vec<&CommandResult> {
		self.commands
			.iter()
			.filter_map(|(_, result)| result.as_ref())
			.take(8)
			.collect()
	}

	/// The serialized block (including omission text) must fit the byte budget.
	pub fn deliverable_block(&self) -> crate::Result<Value> {
		let failures: Vec<_> = self
			.publishes
			.iter()
			.filter_map(|attempt| {
				let failure = attempt.failure.as_ref()?;
				Some(
					json!({"destination": attempt.destination, "code": failure.code, "message": failure.message}),
				)
			})
			.collect();
		let lists = [
			("drive_files", serialize(&self.files)?),
			("failed_publishes", failures),
			("completion_attachments", serialize(&self.attachments)?),
			("outside_versions", serialize(&self.outside_versions)?),
		];
		let total: usize = lists.iter().map(|(_, entries)| entries.len()).sum();
		let mut block = json!({"and_more": format!("and {total} more")});
		for (key, _) in &lists {
			block[*key] = json!([]);
		}
		let mut included = 0;
		'lists: for (key, entries) in lists {
			for entry in entries.into_iter().take(LIST_LIMIT) {
				block[key]
					.as_array_mut()
					.expect("initialized list")
					.push(entry);
				if serde_json::to_vec(&block)?.len() > BLOCK_BYTES {
					block[key].as_array_mut().expect("initialized list").pop();
					break 'lists;
				}
				included += 1;
			}
		}
		if included == total {
			block
				.as_object_mut()
				.expect("evidence object")
				.remove("and_more");
		} else {
			block["and_more"] = json!(format!("and {} more", total - included));
		}
		Ok(block)
	}
}

fn serialize<T: Serialize>(entries: &[T]) -> crate::Result<Vec<Value>> {
	entries
		.iter()
		.map(|entry| serde_json::to_value(entry).map_err(Into::into))
		.collect()
}

impl CommandResult {
	pub fn new(command: String, exit_code: Option<i64>, output: &str) -> Self {
		if output.len() <= 2 * OUTPUT_EDGE_BYTES {
			return Self {
				command,
				exit_code,
				output: output.to_owned(),
				cut_after_bytes: None,
				runner_output_incomplete: false,
			};
		}
		let head = output.floor_char_boundary(OUTPUT_EDGE_BYTES);
		let tail = output.ceil_char_boundary(output.len() - OUTPUT_EDGE_BYTES);
		Self::with_cut(command, exit_code, &output[..head], &output[tail..])
	}

	pub fn with_cut(command: String, exit_code: Option<i64>, head: &str, tail: &str) -> Self {
		let head = &head[..head.floor_char_boundary(OUTPUT_EDGE_BYTES.min(head.len()))];
		let tail = &tail[tail.ceil_char_boundary(tail.len().saturating_sub(OUTPUT_EDGE_BYTES))..];
		Self {
			command,
			exit_code,
			output: format!("{head}{tail}"),
			cut_after_bytes: Some(head.len()),
			runner_output_incomplete: false,
		}
	}
}

/// Collect distinct Markdown inline code spans in their order in the Goal.
pub fn named_commands(goal: &str) -> Vec<String> {
	use pulldown_cmark::{Event, Parser};
	let mut seen = BTreeSet::new();
	Parser::new(goal)
		.filter_map(|event| match event {
			Event::Code(span) if !span.trim().is_empty() => Some(span.into_string()),
			_ => None,
		})
		.filter(|command| seen.insert(command.clone()))
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn record_reports_entries_omitted_by_the_byte_and_list_caps() {
		let evidence = Evidence {
			files: (0..150)
				.map(|version| PublishedFile {
					path: format!("{version}/{}", "a".repeat(512)),
					bytes: 1,
					version,
					digest: "0123456789ab".into(),
				})
				.collect(),
			..Default::default()
		};
		let block = evidence.deliverable_block().unwrap();
		let count = block["drive_files"].as_array().unwrap().len();
		assert!(serde_json::to_vec(&block).unwrap().len() <= 16 * 1024);
		assert!(count > 0 && count < 100);
		assert_eq!(block["and_more"], format!("and {} more", 150 - count));
	}

	#[test]
	fn command_output_keeps_both_edges_and_marks_the_gap() {
		let head = "a".repeat(8192);
		let tail = "b".repeat(8192);
		let result = CommandResult::new(
			"cargo test".into(),
			Some(0),
			&format!("{head}omitted{tail}"),
		);
		assert_eq!(result.output, head + &tail);
		assert_eq!(result.cut_after_bytes, Some(8192));
		assert_eq!(result.exit_code, Some(0));
	}

	#[test]
	fn later_success_clears_only_the_matching_destination() {
		let attempt = |destination: &str, failed: bool| PublishAttempt {
			destination: destination.into(),
			at: Utc::now(),
			failure: failed.then(|| PublishFailure {
				code: "conflict".into(),
				message: "Path changed".into(),
			}),
		};
		let mut evidence = Evidence {
			publishes: vec![attempt("other", false), attempt("reports", true)],
			..Default::default()
		};
		assert!(evidence.veto().unwrap().contains("reports"));
		evidence.publishes.insert(0, attempt("reports", false));
		assert!(evidence.veto().is_none());
	}
}
