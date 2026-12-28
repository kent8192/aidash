//! Which Task Layer paths can be published to a Space Base.

pub mod children;

use crate::agent_plugin::{PluginName, stdio_session::saved_data_directory};
use crate::agent_result::PodNotice;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// What became of the files a completed Task left to its Fold: the current
/// Space Base for a root Task, its parent for a child. A Work Queue releases
/// an item from this and never from the words of the Completion Message.
#[derive(
	Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(tag = "result", content = "detail", rename_all = "snake_case")]
pub enum FoldResult {
	/// Every change in the Fold Scope was taken.
	Published,
	/// The named paths were left out; the others were taken.
	Conflict(String),
	/// None of the Task's own changes were taken.
	Refused(String),
	/// The Task's own changes were taken, but not all those of its children.
	ParticipantFailed(String),
}

impl FoldResult {
	/// Why some of the work did not arrive; `None` when all of it did.
	pub fn withheld(&self) -> Option<&str> {
		match self {
			Self::Published => None,
			Self::Conflict(detail) | Self::Refused(detail) | Self::ParticipantFailed(detail) => {
				Some(detail)
			}
		}
	}

	/// This result once the children in `failed` are counted, each named with
	/// its reason.
	pub fn with_children(self, failed: &[(Uuid, String)]) -> Self {
		match self {
			Self::Published if !failed.is_empty() => Self::ParticipantFailed(
				failed
					.iter()
					.map(|(child, reason)| {
						format!("Child Task {child} did not hand over all its files: {reason}")
					})
					.collect::<Vec<_>>()
					.join("; "),
			),
			own => own,
		}
	}
}

pub const MAX_BYTES: u64 = 2 << 30;
pub const MAX_FILES: usize = 50_000;

pub struct FoldScope {
	pub thread_directory: String,
	duty_directory: Option<String>,
	plugin_directories: BTreeSet<String>,
}

impl FoldScope {
	pub fn new<'a>(
		thread: Uuid,
		duty: Option<Uuid>,
		agents: impl Iterator<Item = &'a str>,
	) -> Self {
		Self {
			thread_directory: format!("threads/{thread}/"),
			duty_directory: duty.map(|d| format!("duties/{d}/")),
			plugin_directories: agents.map(saved_data_directory).collect(),
		}
	}

	pub fn plugin_data(&self, path: &str) -> bool {
		path.rsplit_once('/').is_some_and(|(dir, file)| {
			self.plugin_directories.contains(dir) && PluginName::try_from(file.to_owned()).is_ok()
		})
	}

	/// Where a Work Queue item's results go: `queues/<queue>/<item>/` in the
	/// Thread folder of the item's Task, so they Fold with that Task (#1846).
	pub fn item_output_folder(thread: Uuid, queue: &str, item: &str) -> String {
		format!("/work/threads/{thread}/queues/{queue}/{item}/")
	}

	/// A file in one of this Thread's Item Output Folders. Such a folder
	/// Folds whole: regenerable-tree and `.gitignore` rules do not apply.
	pub fn item_output(&self, path: &str) -> bool {
		path.strip_prefix(&self.thread_directory)
			.and_then(|rest| rest.strip_prefix("queues/"))
			.is_some_and(|rest| {
				let mut parts = rest.splitn(3, '/');
				parts.next().is_some_and(|queue| !queue.is_empty())
					&& parts.next().is_some_and(|item| !item.is_empty())
					&& parts.next().is_some_and(|file| !file.is_empty())
			})
	}

	pub fn includes(&self, path: &str) -> bool {
		if self.item_output(path) {
			return true;
		}
		!regenerable(path)
			&& (path.starts_with(&self.thread_directory)
				|| self
					.duty_directory
					.as_ref()
					.is_some_and(|dir| path.starts_with(dir))
				|| path.starts_with("shared/")
				|| self.plugin_data(path))
	}
}

/// How many Not Folded entries one Completion Message names.
pub const NOT_FOLDED_LIMIT: usize = 20;

/// One out-of-scope place a Fold left in the Task Layer.
#[derive(Debug, PartialEq, Eq)]
pub enum NotFolded {
	/// A file named at the `/work` root, or directly under `threads/` or `duties/`.
	File(String),
	/// A directory, grouped by its top-level name, with the files it holds.
	Directory { path: String, files: usize },
}

impl NotFolded {
	fn display(&self) -> String {
		match self {
			Self::File(path) => format!("/work/{path}"),
			Self::Directory { path, files } => {
				let noun = if *files == 1 { "file" } else { "files" };
				format!("/work/{path}/ ({files} {noun})")
			}
		}
	}
}

impl FoldScope {
	/// Group the changed paths the Fold dropped because they are outside the
	/// Scope (#1448). Regenerable trees and ignored paths are not reported: no
	/// one expects those to survive. Entries are sorted by path.
	pub fn not_folded<'a>(
		&self,
		upper_files: impl IntoIterator<Item = &'a str>,
		children: &'a children::FinalChildren,
		ignores: &FoldIgnores,
	) -> Vec<NotFolded> {
		let child_files = children
			.edits
			.iter()
			.filter(|(_, edit)| edit.is_some())
			.map(|(path, _)| path.as_str());
		let changed = upper_files
			.into_iter()
			.filter(|path| !children.edits.contains_key(*path))
			.chain(child_files);
		let mut groups: BTreeMap<String, Option<usize>> = BTreeMap::new();
		for path in changed {
			// `.aidash/` holds Aidash's own plugin, plugin-data and Duty script
			// copies; Agents do not write there, so it is not reported.
			if path.is_empty()
				|| path.starts_with(".aidash/")
				|| self.includes(path)
				|| regenerable(path)
				|| ignores.ignored(path)
			{
				continue;
			}
			let parts: Vec<_> = path.split('/').collect();
			let owned = matches!(parts[0], "threads" | "duties");
			let depth = if owned { 2 } else { 1 };
			if parts.len() <= depth {
				groups.insert(path.to_owned(), None);
			} else {
				*groups
					.entry(parts[..depth].join("/"))
					.or_insert(Some(0))
					.get_or_insert(0) += 1;
			}
		}
		groups
			.into_iter()
			.map(|(path, files)| match files {
				Some(files) => NotFolded::Directory { path, files },
				None => NotFolded::File(path),
			})
			.collect()
	}
}

/// The Completion Message notice for Not Folded paths, if any. People read it too.
pub fn not_folded_notice(entries: &[NotFolded]) -> Option<PodNotice> {
	if entries.is_empty() {
		return None;
	}
	Some(PodNotice::NotFolded {
		paths: entries
			.iter()
			.take(NOT_FOLDED_LIMIT)
			.map(NotFolded::display)
			.collect(),
		more: entries.len().saturating_sub(NOT_FOLDED_LIMIT),
	})
}

pub fn regenerable(path: &str) -> bool {
	path.split('/').any(|part| {
		matches!(
			part,
			"node_modules" | "target" | ".venv" | "__pycache__" | "dist" | "build" | ".cache"
		)
	})
}

pub fn exceeds_limit(bytes: u64, files: usize) -> bool {
	bytes > MAX_BYTES || files > MAX_FILES
}

pub fn file_directory_conflict<T>(files: &BTreeMap<String, T>, path: &str) -> bool {
	let prefix = format!("{path}/");
	path.match_indices('/')
		.any(|(i, _)| files.contains_key(&path[..i]))
		|| files
			.range(prefix.clone()..)
			.next()
			.is_some_and(|(k, _)| k.starts_with(&prefix))
}

/// Rules keyed by the directory containing each .gitignore.
#[derive(Default)]
pub struct FoldIgnores(BTreeMap<String, ignore::gitignore::Gitignore>);

impl FoldIgnores {
	pub fn add(&mut self, dir: &str, bytes: &[u8]) -> Result<(), ignore::Error> {
		let mut builder = ignore::gitignore::GitignoreBuilder::new("");
		for line in String::from_utf8_lossy(bytes).lines() {
			builder.add_line(None, line)?;
		}
		self.0.insert(dir.to_owned(), builder.build()?);
		Ok(())
	}

	pub fn ignored(&self, path: &str) -> bool {
		let parts: Vec<_> = path.split('/').collect();
		for end in 1..=parts.len() {
			let mut ignored = false;
			for start in 0..end {
				if let Some(matcher) = self.0.get(&parts[..start].join("/")) {
					let matched = matcher.matched(parts[start..end].join("/"), end < parts.len());
					if !matched.is_none() {
						ignored = matched.is_ignore();
					}
				}
			}
			if ignored {
				return true;
			}
		}
		false
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_nested_ignore_can_override_a_file_but_not_an_excluded_parent() {
		let mut rules = FoldIgnores::default();
		rules
			.add("threads/t", b"*.log\nignored/\n/root-only")
			.unwrap();
		rules.add("threads/t/sub", b"!keep.log").unwrap();
		rules.add("threads/t/ignored", b"!keep.log").unwrap();
		assert!(rules.ignored("threads/t/a.log"));
		assert!(rules.ignored("threads/t/root-only"));
		assert!(rules.ignored("threads/t/ignored/keep.log"));
		assert!(!rules.ignored("threads/t/sub/keep.log"));
		assert!(!rules.ignored("threads/t/sub/root-only"));
		assert!(!rules.ignored("shared/a.log"));
	}

	#[test]
	fn fold_uses_exact_directory_and_plugin_owners() {
		let thread = Uuid::new_v4();
		let duty = Uuid::new_v4();
		let scope = FoldScope::new(thread, Some(duty), ["one"].into_iter());
		for p in [
			format!("threads/{thread}/Cargo.toml"),
			format!("duties/{duty}/readme"),
			"shared/log".into(),
			format!("{}/demo", saved_data_directory("one")),
		] {
			assert!(scope.includes(&p), "{p}");
		}
		for p in [
			format!("threads/{duty}/readme"),
			format!("duties/{thread}/readme"),
			format!("{}/demo", saved_data_directory("other")),
			format!("threads/{thread}/src/target/file"),
			"shared-old/log".into(),
			"etc/config".into(),
		] {
			assert!(!scope.includes(&p), "{p}");
		}
		assert!(!exceeds_limit(MAX_BYTES, MAX_FILES));
		assert!(exceeds_limit(MAX_BYTES + 1, 0));
		assert!(exceeds_limit(0, MAX_FILES + 1));
	}

	#[test]
	fn not_folded_groups_by_top_level_name_and_skips_expected_drops() {
		let thread = Uuid::new_v4();
		let other = Uuid::new_v4();
		let scope = FoldScope::new(thread, None, std::iter::empty());
		let mut rules = FoldIgnores::default();
		rules.add("", b"*.tmp").unwrap();
		let own = format!("threads/{thread}/kept.txt");
		let theirs = format!("threads/{other}/a/b.txt");
		let theirs_two = format!("threads/{other}/c.txt");
		let found = scope.not_folded(
			[
				"ocr_manifest.json",
				"tmp/a",
				"tmp/b/c",
				"tmp/d",
				"shared/ok",
				own.as_str(),
				theirs.as_str(),
				theirs_two.as_str(),
				"node_modules/x/y",
				".aidash/plugin-data/p/state",
				"scratch.tmp",
			],
			&children::FinalChildren::default(),
			&rules,
		);
		assert_eq!(
			found,
			vec![
				NotFolded::File("ocr_manifest.json".into()),
				NotFolded::Directory {
					path: format!("threads/{other}"),
					files: 2
				},
				NotFolded::Directory {
					path: "tmp".into(),
					files: 3
				},
			]
		);
	}
}
