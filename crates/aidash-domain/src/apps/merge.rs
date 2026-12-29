//! Merging a new version of the app a customized app came from (#1658 d42).
use schemars::JsonSchema;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

type Files = BTreeMap<String, String>;

/// Written anew for each version, so a merge always shows both sides of it.
pub const MANIFEST_FILE: &str = "app.json";
/// Left out of every scaffolded package.
const UNCARRIED_FILE: &str = "README.md";

/// A file both sides changed. `None` means the file is not on that side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Conflict {
	pub path: String,
	pub base: Option<String>,
	pub upstream: Option<String>,
}

/// The customized files with what only the other app changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Merged {
	/// A file in conflict keeps the customized side.
	pub files: Files,
	/// The files taken, changed or removed as the other app has them now.
	pub taken: Vec<String>,
	pub conflicts: Vec<Conflict>,
}

/// Merges file by file: a side that did not change a file gives way to the other
/// one, and a file both changed in different ways is a conflict to settle.
pub fn merge_upstream(base: &Files, customized: &Files, upstream: &Files) -> Merged {
	let mut merged = Merged {
		files: customized.clone(),
		taken: vec![],
		conflicts: vec![],
	};
	let paths: BTreeSet<&String> = base
		.keys()
		.chain(customized.keys())
		.chain(upstream.keys())
		.filter(|path| path.as_str() != UNCARRIED_FILE)
		.collect();
	for path in paths {
		let (old, mine, theirs) = (base.get(path), customized.get(path), upstream.get(path));
		if old == theirs || mine == theirs {
			continue;
		}
		if path != MANIFEST_FILE && mine == old {
			match theirs {
				Some(text) => merged.files.insert(path.clone(), text.clone()),
				None => merged.files.remove(path),
			};
			merged.taken.push(path.clone());
		} else {
			merged.conflicts.push(Conflict {
				path: path.clone(),
				base: old.cloned(),
				upstream: theirs.cloned(),
			});
		}
	}
	merged
}
