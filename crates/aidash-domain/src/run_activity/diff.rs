//! A change of a file as people read it.
use similar::{ChangeTag, TextDiff};
use std::time::Duration;

/// A close enough diff is better than one that holds up the Workspace.
const PATIENCE: Duration = Duration::from_millis(200);

/// A unified diff and how many lines it adds and removes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileDiff {
	pub text: String,
	pub added_lines: usize,
	pub removed_lines: usize,
}

impl FileDiff {
	pub fn new(path: &str, old: &str, new: &str) -> Self {
		let diff = TextDiff::configure().timeout(PATIENCE).diff_lines(old, new);
		let count = |tag| {
			diff.iter_all_changes()
				.filter(|change| change.tag() == tag)
				.count()
		};
		Self {
			text: diff
				.unified_diff()
				.context_radius(3)
				.header(path, path)
				.to_string(),
			added_lines: count(ChangeTag::Insert),
			removed_lines: count(ChangeTag::Delete),
		}
	}

	/// One call can change several files.
	pub fn join(self, next: Self) -> Self {
		Self {
			text: self.text + &next.text,
			added_lines: self.added_lines + next.added_lines,
			removed_lines: self.removed_lines + next.removed_lines,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_change_is_a_unified_diff_with_its_counts() {
		let changed = FileDiff::new("/work/a.md", "one\ntwo\nthree\n", "one\n2\nthree\nfour\n");
		assert_eq!(
			changed.text,
			"--- /work/a.md\n+++ /work/a.md\n@@ -1,3 +1,4 @@\n one\n-two\n+2\n three\n+four\n"
		);
		assert_eq!((changed.added_lines, changed.removed_lines), (2, 1));

		let written = FileDiff::new("b", "", "x\ny");
		assert_eq!((written.added_lines, written.removed_lines), (2, 0));
		let both = changed.clone().join(written);
		assert!(both.text.starts_with(&changed.text) && both.text.contains("+++ b\n"));
		assert_eq!((both.added_lines, both.removed_lines), (4, 1));
	}
}
