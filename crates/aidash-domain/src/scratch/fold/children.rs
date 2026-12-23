//! Child edits and the conflicting versions a parent keeps when its final Fold ends.
use super::file_directory_conflict;
use crate::capabilities::Digest;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

type Files = BTreeMap<String, Digest>;

pub struct ChildConflict {
	pub child: Uuid,
	pub path: String,
	pub kind: String,
	pub parent_content: Option<Digest>,
	pub child_content: Option<Digest>,
}

pub fn diff(a: &Files, b: &Files) -> BTreeMap<String, Option<Digest>> {
	a.keys()
		.chain(b.keys())
		.filter(|p| a.get(*p) != b.get(*p))
		.map(|p| (p.clone(), b.get(p).copied()))
		.collect()
}

#[derive(Default)]
pub struct FinalChildren {
	pub edits: BTreeMap<String, Option<Digest>>,
	pub prior: Files,
	// The parent version and each conflicting child's version (including removals)
	// remain rooted in this parent's private manifest even after a child is cleared.
	parents: BTreeMap<String, Option<Digest>>,
	children: BTreeMap<Uuid, BTreeMap<String, ChildConflict>>,
}

impl FinalChildren {
	pub fn from_views(before: Files, after: &Files, conflicts: Vec<ChildConflict>) -> Self {
		let mut value = Self {
			edits: diff(&before, after),
			prior: before,
			..Default::default()
		};
		for conflict in conflicts {
			let path = &conflict.path;
			value.parents.insert(path.clone(), after.get(path).copied());
			value
				.children
				.entry(conflict.child)
				.or_default()
				.insert(path.clone(), conflict);
		}
		value
	}

	pub fn blocked(&self, path: &str) -> bool {
		self.parents.contains_key(path) || file_directory_conflict(&self.parents, path)
	}

	/// What the Fold did not publish, or `None` when it published all of it.
	/// `own` is what the parent itself changed over the tree the archive is
	/// restored on: that tree does not show it, so an archive keeps it too.
	pub fn leftovers(
		self,
		accepted: &BTreeSet<String>,
		own: BTreeMap<String, Option<Digest>>,
	) -> Option<(Files, serde_json::Value)> {
		let mut edits = self.edits;
		edits.retain(|path, _| !accepted.contains(path));
		if edits.is_empty() && self.children.is_empty() {
			return None;
		}
		for (path, change) in own {
			if !accepted.contains(&path) {
				edits.entry(path).or_insert(change);
			}
		}
		let mut manifest = Files::new();
		let mut reference = |d: Option<Digest>| {
			d.map(|d| {
				manifest.insert(format!("files/{d}"), d);
				d.to_string()
			})
		};
		let edits: BTreeMap<_, _> = edits.into_iter().map(|(p, d)| (p, reference(d))).collect();
		let parents: BTreeMap<_, _> = self
			.parents
			.into_iter()
			.map(|(p, d)| (p, reference(d)))
			.collect();
		let children: BTreeMap<_, BTreeMap<_, _>> = self
			.children
			.into_iter()
			.map(|(child, paths)| {
				(
					child,
					paths
						.into_iter()
						.map(|(p, conflict)| {
							(
								p,
								serde_json::json!({
									"kind":conflict.kind,
									"child":reference(conflict.child_content),
									"parent":reference(conflict.parent_content),
								}),
							)
						})
						.collect(),
				)
			})
			.collect();
		Some((
			manifest,
			serde_json::json!({"edits":edits,"parent":parents,"children":children}),
		))
	}
}

/// Lay a retained archive over `work`: the edits the Fold did not publish, then
/// the parent's side of each conflict. The children's variants stay in the
/// archive and never show as ordinary files (#1769 T30). `None` when `index` and
/// `archive` do not belong together; `work` is then unusable.
#[must_use]
pub fn restore(index: &[u8], archive: &Files, work: &mut Files) -> Option<()> {
	#[derive(serde::Deserialize)]
	struct Index {
		edits: BTreeMap<String, Option<String>>,
		parent: BTreeMap<String, Option<String>>,
	}
	let index: Index = serde_json::from_slice(index).ok()?;
	for (path, digest) in index.edits.into_iter().chain(index.parent) {
		let Some(digest) = digest else {
			work.remove(&path);
			continue;
		};
		let file = *archive.get(&format!("files/{digest}"))?;
		if file.to_string() != digest {
			return None;
		}
		// A file and a directory cannot share a name.
		let below = format!("{path}/");
		work.retain(|other, _| {
			!other.starts_with(&below)
				&& !path
					.strip_prefix(other.as_str())
					.is_some_and(|rest| rest.starts_with('/'))
		});
		work.insert(path, file);
	}
	Some(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn conflicting_versions_are_retained_even_after_later_children_edit_the_path() {
		let older = Digest::from_bytes([1; 32]);
		let incoming = Digest::from_bytes([2; 32]);
		let later = Digest::from_bytes([3; 32]);
		let child = Uuid::new_v4();
		let deleted = Uuid::new_v4();
		let before = Files::from([("dir/file".into(), older), ("removed".into(), older)]);
		let after = Files::from([
			("dir/file".into(), later),
			("shared/saved".into(), incoming),
		]);
		let conflicts = vec![
			ChildConflict {
				child,
				path: "dir/file".into(),
				kind: "both_modified".into(),
				parent_content: Some(older),
				child_content: Some(incoming),
			},
			ChildConflict {
				child: deleted,
				path: "dir/file".into(),
				kind: "modify_delete".into(),
				parent_content: Some(later),
				child_content: None,
			},
		];
		let merged = FinalChildren::from_views(before, &after, conflicts);
		for path in ["dir", "dir/file", "dir/file/nested"] {
			assert!(merged.blocked(path));
		}
		assert!(!merged.blocked("dir/file2"));
		assert!(!merged.blocked("dir/other"));
		let (pins, index) = merged
			.leftovers(&BTreeSet::from(["shared/saved".into()]), BTreeMap::new())
			.unwrap();
		assert_eq!(
			index["edits"],
			json!({"dir/file":later.to_string(), "removed":null})
		);
		assert_eq!(index["parent"], json!({"dir/file":later.to_string()}));
		assert_eq!(
			index["children"][child.to_string()]["dir/file"],
			json!({"kind":"both_modified","parent":older.to_string(),"child":incoming.to_string()})
		);
		assert_eq!(
			index["children"][deleted.to_string()]["dir/file"],
			json!({"kind":"modify_delete","parent":later.to_string(),"child":null})
		);
		assert_eq!(pins.len(), 3);
		for digest in [older, incoming, later] {
			assert_eq!(pins[&format!("files/{digest}")], digest);
		}
	}

	#[test]
	fn a_retained_archive_restores_paths_with_the_parents_side_of_conflicts() {
		let [old, mine, theirs, extra] = [1, 2, 3, 4].map(|n| Digest::from_bytes([n; 32]));
		let before = Files::from([
			("kept".into(), old),
			("removed".into(), old),
			("both".into(), old),
			("node".into(), old),
		]);
		let after = Files::from([
			("kept".into(), old),
			("both".into(), mine),
			("node/now-a-directory".into(), extra),
			("published".into(), extra),
		]);
		let conflict = ChildConflict {
			child: Uuid::new_v4(),
			path: "both".into(),
			kind: "both_modified".into(),
			parent_content: Some(mine),
			child_content: Some(theirs),
		};
		let (archive, index) = FinalChildren::from_views(before.clone(), &after, vec![conflict])
			.leftovers(&BTreeSet::from(["published".into()]), BTreeMap::new())
			.unwrap();
		let index = serde_json::to_vec(&index).unwrap();
		let mut work = before;
		restore(&index, &archive, &mut work).unwrap();
		assert_eq!(
			work,
			Files::from([
				("kept".into(), old),
				("both".into(), mine),
				("node/now-a-directory".into(), extra),
			])
		);
		// An index whose content the archive lacks restores nothing.
		assert!(restore(&index, &Files::new(), &mut work).is_none());
	}

	#[test]
	fn an_archive_keeps_what_the_parent_wrote_over_the_tree_it_is_restored_on() {
		let [old, mine, theirs] = [1, 2, 3].map(|n| Digest::from_bytes([n; 32]));
		// The released Layer still shows its lower; its upper is gone.
		let lower = Files::from([("both".into(), old), ("dropped".into(), old)]);
		let before = Files::from([
			("both".into(), mine),
			("src/main.rs".into(), mine),
			("shared/out".into(), mine),
		]);
		let mut after = before.clone();
		after.insert("src/child.rs".into(), theirs);
		let accepted = BTreeSet::from(["shared/out".to_owned()]);
		let own = diff(&lower, &before);
		let children = || FinalChildren::from_views(before.clone(), &after, vec![]);
		let (archive, index) = children().leftovers(&accepted, own.clone()).unwrap();
		let mut work = lower.clone();
		restore(&serde_json::to_vec(&index).unwrap(), &archive, &mut work).unwrap();
		after.remove("shared/out");
		assert_eq!(work, after);
		// The parent's own files alone keep no archive: its copy has them.
		let all = BTreeSet::from(["shared/out".into(), "src/child.rs".into()]);
		assert!(
			FinalChildren::from_views(before, &work, vec![])
				.leftovers(&all, own)
				.is_none()
		);
	}

	#[test]
	fn fully_published_child_changes_leave_no_private_manifest() {
		let old = Digest::from_bytes([1; 32]);
		let next = Digest::from_bytes([2; 32]);
		let before = Files::from([("shared/a".into(), old), ("shared/b".into(), old)]);
		let after = Files::from([("shared/a".into(), next), ("shared/c".into(), next)]);
		let merged = FinalChildren::from_views(before, &after, vec![]);
		assert_eq!(merged.edits["shared/b"], None);
		assert_eq!(merged.edits["shared/c"], Some(next));
		let published = merged.edits.keys().cloned().collect();
		assert!(merged.leftovers(&published, BTreeMap::new()).is_none());
	}
}
