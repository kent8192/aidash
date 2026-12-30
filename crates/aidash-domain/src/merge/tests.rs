use super::*;

struct Bytes;
impl ContentLoader for Bytes {
	type Error = std::convert::Infallible;
	fn load<'a>(&'a self, digest: &str) -> Result<&'a [u8], Self::Error> {
		unreachable!("unexpected load of {digest}")
	}
}
struct Inputs<'a>([&'a [u8]; 3]);
impl ContentLoader for Inputs<'_> {
	type Error = ();
	fn load(&self, id: &str) -> Result<&[u8], ()> {
		match id {
			"b" => Ok(self.0[0]),
			"o" => Ok(self.0[1]),
			"t" => Ok(self.0[2]),
			_ => Err(()),
		}
	}
}
fn content(path: &str, inputs: [&str; 3], key: Option<&str>) -> Result<String, ConflictKind> {
	match merge_path(
		path,
		Some("b"),
		Some("o"),
		Some("t"),
		key,
		&Inputs(inputs.map(str::as_bytes)),
	)
	.unwrap()
	{
		Resolution::Merged(bytes) => Ok(String::from_utf8(bytes).unwrap()),
		Resolution::Conflict(e) => Err(e.kind),
		other => panic!("{other:?}"),
	}
}
#[test]
fn manifest_classifies_one_sided_and_concurrent_changes_without_loading_bytes() {
	use Resolution::*;
	let m = |entries: &[(&str, &str)]| {
		entries
			.iter()
			.map(|(k, v)| (k.to_string(), v.to_string()))
			.collect()
	};
	let base = m(&[("stable", "a"), ("removed", "a"), ("race", "a")]);
	let ours = m(&[
		("stable", "a"),
		("new", "b"),
		("same", "b"),
		("race", "b"),
		("both", "b"),
	]);
	let theirs = m(&[
		("stable", "a"),
		("removed", "a"),
		("same", "b"),
		("their", "c"),
		("both", "c"),
	]);
	let result = merge(&base, &ours, &theirs, &BTreeMap::new(), &Bytes).unwrap();
	assert_eq!(result["stable"], Unchanged);
	assert_eq!(result["same"], Identical);
	assert_eq!(result["removed"], TakeOurs);
	assert_eq!(result["new"], TakeOurs);
	assert_eq!(result["their"], TakeTheirs);
	for (path, kind, base, theirs) in [
		("race", ConflictKind::ModifyDelete, Some("a"), None),
		("both", ConflictKind::AddAdd, None, Some("c")),
	] {
		assert_eq!(
			result[path],
			Conflict(super::Conflict {
				kind,
				base: base.map(str::to_owned),
				ours: Some("b".into()),
				theirs: theirs.map(str::to_owned)
			})
		);
	}
}
#[test]
fn nonoverlapping_lines_and_structured_keys_merge() {
	assert_eq!(
		content("a.txt", ["a\nb\nc", "A\nb\nc", "a\nb\nC"], None).unwrap(),
		"A\nb\nC"
	);
	for (ext, b, o, t) in [
		(
			"json",
			r#"{"s":{"a":1,"b":2}}"#,
			r#"{"s":{"a":3,"b":2}}"#,
			r#"{"s":{"a":1,"b":4}}"#,
		),
		(
			"yaml",
			"s: {a: 1, b: 2}",
			"s: {a: 3, b: 2}",
			"s: {a: 1, b: 4}",
		),
		("toml", "[s]\na=1\nb=2", "[s]\na=3\nb=2", "[s]\na=1\nb=4"),
	] {
		let path = format!("data.{ext}");
		let result = content(&path, [b, o, t], None).unwrap();
		let doc: serde_json::Value = match ext {
			"toml" => toml::from_str(&result).unwrap(),
			_ => serde_yaml::from_str(&result).unwrap(),
		};
		assert_eq!(doc, serde_json::json!({"s":{"a":3,"b":4}}));
		assert_eq!(
			content(&path, [b, o, "[["], None),
			Err(ConflictKind::FormatParseFailure)
		);
		assert_eq!(
			content(&path, [b, o, &o.replace('3', "7")], None),
			Err(ConflictKind::BothModified)
		);
	}
}
#[test]
fn conflicting_content_never_falls_back_to_overwrite() {
	assert_eq!(
		content("x", ["a", "b", "c"], None),
		Err(ConflictKind::BothModified)
	);
	assert_eq!(
		content("x", ["a\0", "b", "c"], None),
		Err(ConflictKind::Binary)
	);
	assert!(matches!(
		merge_path(
			"Cargo.lock",
			Some("old"),
			Some("new"),
			Some("new"),
			None,
			&Bytes
		)
		.unwrap(),
		Resolution::Conflict(super::Conflict {
			kind: ConflictKind::Lockfile,
			..
		})
	));
	assert_eq!(
		content("diagram.pdf", ["%PDF-a", "%PDF-b", "%PDF-c"], None),
		Err(ConflictKind::Binary)
	);
	assert_eq!(
		content("json", ["x\ny", "X\ny", "x\nY"], None).unwrap(),
		"X\nY"
	);
	for name in [
		"Cargo.lock",
		"package-lock.json",
		"pnpm-lock.yaml",
		"yarn.lock",
		"poetry.lock",
		"uv.lock",
		"Gemfile.lock",
		"composer.lock",
		"go.sum",
	] {
		assert_eq!(
			content(&format!("dir/{name}"), ["a", "b", "c"], None),
			Err(ConflictKind::Lockfile)
		);
	}
}
#[test]
fn csv_key_allows_independent_cells_in_one_row() {
	let b = "id,x,y\n1,a,b\n";
	let o = "id,x,y\n1,A,b\n";
	let t = "id,x,y\n1,a,B\n";
	assert_eq!(
		content("t.csv", [b, o, t], Some("id")).unwrap(),
		"id,x,y\n1,A,B\n"
	);
	assert_eq!(
		content("t.csv", [b, o, t], None),
		Err(ConflictKind::BothModified)
	);
	assert_eq!(
		content("t.csv", [b, o, "id,x,y\n1,C,b\n"], Some("id")),
		Err(ConflictKind::CsvCellChanged)
	);
	assert_eq!(
		content("t.csv", [b, o, "id,x,z\n1,a,b\n"], None),
		Err(ConflictKind::CsvHeaderChanged)
	);
}
#[test]
fn notebook_keeps_outputs_with_winning_source() {
	let doc = |source: &str, output: i32| {
		serde_json::json!({"nbformat":4,"nbformat_minor":5,"cells":[{"id":"x","source":source,"outputs":[output],"execution_count":output}]}).to_string()
	};
	let (b, o, t) = (doc("a", 1), doc("b", 2), doc("a", 3));
	let value: serde_json::Value =
		serde_json::from_str(&content("x.ipynb", [&b, &o, &t], None).unwrap()).unwrap();
	assert_eq!(
		value["cells"][0],
		serde_json::json!({"id":"x","source":"b","outputs":[2],"execution_count":2})
	);
	assert_eq!(
		content("x.ipynb", [&b, &doc("a", 2), &t], None),
		Err(ConflictKind::NotebookOutputsChanged)
	);
	assert_eq!(
		content("x.ipynb", [&b, &o, &t.replace("\"id\":\"x\",", "")], None),
		Err(ConflictKind::NotebookMissingCellIds)
	);
}

#[test]
fn notebook_merges_an_identical_cell_edit_once_alongside_independent_edits() {
	use serde_json::json;

	let notebook = |n: i32, north: i32, south: i32| {
		json!({
			"nbformat": 4, "nbformat_minor": 5, "metadata": {},
			"cells": [
				{
					"id": "compute", "cell_type": "code", "metadata": {},
					"source": [format!("print({n})")], "execution_count": n,
					"outputs": [{"output_type": "stream", "name": "stdout", "text": [format!("{n}\n")]}]
				},
				{"id": "north", "cell_type": "markdown", "metadata": {}, "source": [north.to_string()]},
				{"id": "south", "cell_type": "markdown", "metadata": {}, "source": [south.to_string()]}
			]
		})
	};
	let base = notebook(1, 32, 33).to_string();
	let ours = notebook(2, 37, 33).to_string();
	let theirs = notebook(2, 32, 36);
	let merge = |base: &str, other: &serde_json::Value| {
		content("check.ipynb", [base, &ours, &other.to_string()], None)
	};
	let merged: serde_json::Value = serde_json::from_str(&merge(&base, &theirs).unwrap()).unwrap();
	assert_eq!(merged, notebook(2, 37, 36));

	for (field, value) in [("outputs", json!([])), ("execution_count", json!(3))] {
		let mut different = theirs.clone();
		different["cells"][0][field] = value;
		assert_eq!(
			merge(&base, &different),
			Err(ConflictKind::NotebookOutputsChanged)
		);
	}

	let mut unexecuted = notebook(2, 32, 33);
	unexecuted["cells"][0]["outputs"] = json!([]);
	unexecuted["cells"][0]["execution_count"] = json!(null);
	assert_eq!(
		merge(&unexecuted.to_string(), &theirs),
		Err(ConflictKind::NotebookOutputsChanged)
	);
}

#[test]
fn independent_notebook_insertions_at_the_same_position_keep_both_cell_ids() {
	let doc = |ids: &[&str]| {
		serde_json::json!({"nbformat":4,"nbformat_minor":5,"cells":ids.iter().map(|id|serde_json::json!({"id":id,"source":id})).collect::<Vec<_>>()}).to_string()
	};
	let merged = content(
		"file.ipynb",
		[
			&doc(&["first"]),
			&doc(&["first", "left"]),
			&doc(&["first", "right"]),
		],
		None,
	)
	.unwrap();
	let merged: serde_json::Value = serde_json::from_str(&merged).unwrap();
	assert_eq!(
		merged["cells"]
			.as_array()
			.unwrap()
			.iter()
			.map(|c| c["id"].as_str().unwrap())
			.collect::<Vec<_>>(),
		["first", "left", "right"]
	);
}
