use super::{ConflictKind as K, sequence};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn merge(path: &str, bytes: [&[u8]; 3], key: Option<&str>) -> Result<Vec<u8>, K> {
	fn decode(b: &[u8]) -> Result<&str, K> {
		if b.iter()
			.any(|byte| byte.is_ascii_control() && !matches!(*byte, b'\n' | b'\r' | b'\t' | 0x0c))
			|| [b"%PDF-".as_slice(), b"GIF87a", b"GIF89a"]
				.iter()
				.any(|magic| b.starts_with(magic))
		{
			return Err(K::Binary);
		}
		std::str::from_utf8(b).map_err(|_| K::Binary)
	}
	let [b, o, t] = bytes;
	let texts = [decode(b)?, decode(o)?, decode(t)?];
	match std::path::Path::new(path)
		.extension()
		.and_then(|ext| ext.to_str())
		.unwrap_or_default()
		.to_ascii_lowercase()
		.as_str()
	{
		"json" => {
			let [b, o, t] = parse3(texts, serde_json::from_str::<Value>)?;
			serde_json::to_vec_pretty(&json_merge(&b, &o, &t)?).map_err(|_| K::FormatParseFailure)
		}
		"yaml" | "yml" => {
			let [b, o, t] = parse3(texts, serde_yaml::from_str::<serde_yaml::Value>)?;
			serde_yaml::to_string(&yaml_merge(&b, &o, &t)?)
				.map(String::into_bytes)
				.map_err(|_| K::FormatParseFailure)
		}
		"toml" => {
			let [b, o, t] = parse3(texts, toml::from_str::<toml::Value>)?;
			toml::to_string_pretty(&toml_merge(&b, &o, &t)?)
				.map(String::into_bytes)
				.map_err(|_| K::FormatParseFailure)
		}
		"csv" => csv_merge(texts, key),
		"ipynb" => notebook(texts),
		_ => lines(texts),
	}
}

fn parse3<'a, T, E>(
	[b, o, t]: [&'a str; 3],
	parse: impl Fn(&'a str) -> Result<T, E>,
) -> Result<[T; 3], K> {
	Ok([
		parse(b).map_err(|_| K::FormatParseFailure)?,
		parse(o).map_err(|_| K::FormatParseFailure)?,
		parse(t).map_err(|_| K::FormatParseFailure)?,
	])
}
fn lines(texts: [&str; 3]) -> Result<Vec<u8>, K> {
	let [b, o, t] = texts.map(|s| s.split_inclusive('\n').collect::<Vec<_>>());
	Ok(sequence::merge(&b, &o, &t, false)?.concat().into_bytes())
}

fn choose<'a, T: PartialEq>(
	b: Option<&'a T>,
	o: Option<&'a T>,
	t: Option<&'a T>,
) -> Result<Option<&'a T>, K> {
	if o == t || b == t {
		Ok(o)
	} else if b == o {
		Ok(t)
	} else {
		Err(K::BothModified)
	}
}

// Use each format's native value tree to preserve TOML dates and non-string YAML keys.
macro_rules! mapping_merge {
	($name:ident,$ty:ty,$variant:path) => {
		fn $name(b: &$ty, o: &$ty, t: &$ty) -> Result<$ty, K> {
			if let Ok(Some(v)) = choose(Some(b), Some(o), Some(t)) {
				return Ok(v.clone());
			}
			let ($variant(b), $variant(o), $variant(t)) = (b, o, t) else {
				return Err(K::BothModified);
			};
			let mut out = b.clone();
			for key in b
				.keys()
				.chain(o.keys().filter(|k| !b.contains_key(*k)))
				.chain(
					t.keys()
						.filter(|k| !b.contains_key(*k) && !o.contains_key(*k)),
				) {
				let (b, o, t) = (b.get(key), o.get(key), t.get(key));
				match choose(b, o, t) {
					Ok(None) => {
						out.remove(key);
					}
					Ok(Some(v)) => {
						out.insert(key.clone(), v.clone());
					}
					Err(_) => {
						let (Some(b), Some(o), Some(t)) = (b, o, t) else {
							return Err(K::BothModified);
						};
						out.insert(key.clone(), $name(b, o, t)?);
					}
				}
			}
			Ok($variant(out))
		}
	};
}
mapping_merge!(json_merge, Value, Value::Object);
mapping_merge!(yaml_merge, serde_yaml::Value, serde_yaml::Value::Mapping);
mapping_merge!(toml_merge, toml::Value, toml::Value::Table);

fn csv_merge(texts: [&str; 3], key: Option<&str>) -> Result<Vec<u8>, K> {
	let [mut b, mut o, mut t] = texts.map(|s| csv::Reader::from_reader(s.as_bytes()));
	let header = b.headers().map_err(|_| K::FormatParseFailure)?.clone();
	for r in [&mut o, &mut t] {
		if r.headers().map_err(|_| K::FormatParseFailure)? != &header {
			return Err(K::CsvHeaderChanged);
		}
	}
	let Some(key) = key else { return lines(texts) };
	let mut indices = header
		.iter()
		.enumerate()
		.filter(|(_, s)| *s == key)
		.map(|(i, _)| i);
	let index = indices.next().ok_or(K::FormatParseFailure)?;
	if indices.next().is_some() {
		return Err(K::FormatParseFailure);
	}
	let rows = |mut r: csv::Reader<&[u8]>| {
		let mut map = BTreeMap::new();
		let mut order = Vec::new();
		for row in r.records() {
			let row = row.map_err(|_| K::FormatParseFailure)?;
			let id = row.get(index).ok_or(K::FormatParseFailure)?.to_owned();
			if map.insert(id.clone(), row).is_some() {
				return Err(K::FormatParseFailure);
			}
			order.push(id);
		}
		Ok((order, map))
	};
	let ((bo, b), (oo, o), (to, t)) = (rows(b)?, rows(o)?, rows(t)?);
	let mut writer = csv::Writer::from_writer(Vec::new());
	writer
		.write_record(&header)
		.map_err(|_| K::FormatParseFailure)?;
	for id in &bo {
		if choose(b.get(id), o.get(id), t.get(id)).is_err()
			&& (!o.contains_key(id) || !t.contains_key(id))
		{
			return Err(K::CsvCellChanged);
		}
	}
	let order = sequence::merge(&bo, &oo, &to, true)?;
	let mut visited = BTreeSet::new();
	for id in &order {
		if !visited.insert(id) {
			return Err(K::CsvCellChanged);
		}
		let (b, o, t) = (b.get(id), o.get(id), t.get(id));
		let row = match choose(b, o, t) {
			Ok(None) => continue,
			Ok(Some(row)) => row.clone(),
			Err(_) => {
				let (Some(b), Some(o), Some(t)) = (b, o, t) else {
					return Err(K::CsvCellChanged);
				};
				let mut row = csv::StringRecord::new();
				for i in 0..header.len() {
					row.push_field(if o[i] == t[i] || t[i] == b[i] {
						&o[i]
					} else if o[i] == b[i] {
						&t[i]
					} else {
						return Err(K::CsvCellChanged);
					});
				}
				row
			}
		};
		writer
			.write_record(&row)
			.map_err(|_| K::FormatParseFailure)?;
	}
	writer.into_inner().map_err(|_| K::FormatParseFailure)
}

/// A notebook without its cells, the cell ids in order, and the cells by id.
type NotebookParts = (Value, Vec<String>, BTreeMap<String, Value>);

fn notebook(texts: [&str; 3]) -> Result<Vec<u8>, K> {
	fn split(mut doc: Value) -> Result<NotebookParts, K> {
		let major = doc["nbformat"].as_u64().ok_or(K::FormatParseFailure)?;
		let minor = doc["nbformat_minor"]
			.as_u64()
			.ok_or(K::FormatParseFailure)?;
		if (major, minor) < (4, 5) {
			return Err(K::NotebookMissingCellIds);
		}
		let cells = doc
			.as_object_mut()
			.and_then(|obj| obj.remove("cells"))
			.ok_or(K::FormatParseFailure)?;
		let mut order = Vec::new();
		let mut map = BTreeMap::new();
		for cell in cells.as_array().ok_or(K::FormatParseFailure)? {
			let id = cell["id"]
				.as_str()
				.filter(|id| !id.is_empty())
				.ok_or(K::NotebookMissingCellIds)?
				.to_owned();
			if map.insert(id.clone(), cell.clone()).is_some() {
				return Err(K::NotebookMissingCellIds);
			}
			order.push(id);
		}
		Ok((doc, order, map))
	}
	let [b, o, t] = parse3(texts, serde_json::from_str)?;
	let ((bd, bo, b), (od, oo, o), (td, to, t)) = (split(b)?, split(o)?, split(t)?);
	let mut doc = json_merge(&bd, &od, &td)?;
	let mut cells = BTreeMap::new();
	for id in b
		.keys()
		.chain(o.keys())
		.chain(t.keys())
		.collect::<BTreeSet<_>>()
	{
		let (b, o, t) = (b.get(id), o.get(id), t.get(id));
		let cell = match (b, o, t) {
			(Some(b), Some(o), Some(t)) => cell(b, o, t)?,
			_ => match choose(b, o, t)? {
				Some(v) => v.clone(),
				None => continue,
			},
		};
		cells.insert(id.clone(), cell);
	}
	let order = sequence::merge(&bo, &oo, &to, true)?;
	doc["cells"] = Value::Array(
		order
			.iter()
			.map(|id| cells.remove(id).ok_or(K::BothModified))
			.collect::<Result<_, _>>()?,
	);
	if !cells.is_empty() {
		return Err(K::BothModified);
	}
	serde_json::to_vec_pretty(&doc).map_err(|_| K::FormatParseFailure)
}

fn cell(b: &Value, o: &Value, t: &Value) -> Result<Value, K> {
	fn outputs(cell: &Value) -> (Option<&Value>, Option<&Value>) {
		(cell.get("outputs"), cell.get("execution_count"))
	}
	let winner = if o["source"] == t["source"] {
		let (base, ours, theirs) = (outputs(b), outputs(o), outputs(t));
		// ADR 0182 keeps concurrent output-only edits in conflict on unchanged source.
		if ours == base {
			t
		} else if theirs == base || (o["source"] != b["source"] && ours == theirs) {
			o
		} else {
			return Err(K::NotebookOutputsChanged);
		}
	} else if b["source"] == t["source"] {
		o
	} else if b["source"] == o["source"] {
		t
	} else {
		return Err(K::BothModified);
	};
	let strip = |v: &Value| {
		let mut v = v.clone();
		let obj = v.as_object_mut().ok_or(K::FormatParseFailure)?;
		obj.remove("outputs");
		obj.remove("execution_count");
		Ok(v)
	};
	let mut merged = json_merge(&strip(b)?, &strip(o)?, &strip(t)?)?;
	for field in ["outputs", "execution_count"] {
		if let Some(value) = winner.get(field) {
			merged[field] = value.clone();
		}
	}
	Ok(merged)
}
