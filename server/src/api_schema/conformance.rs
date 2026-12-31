//! Holds what the server really answers against the shapes that the web client was written for.
use super::*;
use std::collections::BTreeSet;

/// What the server tells beyond the client's own types, on purpose.
const EXTRA: &[&str] = &[
	"past_claims",
	"approvals",
	"created_by",
	"deleted_at",
	"retention_days",
	"task_id",
	"workspace_id",
	"created_at",
	"phase_changed_at",
	"decided_at",
];

fn resolved<'a>(schema: &'a Value, all: &'a Value) -> &'a Value {
	match schema["$ref"].as_str() {
		Some(name) => &all[name.rsplit('/').next().unwrap()],
		None => schema,
	}
}

/// The names an object of `schema` may have. `None` if it may have any.
fn names(schema: &Value, all: &Value, found: &mut BTreeSet<String>) -> Option<()> {
	let schema = resolved(schema, all);
	let mut described = false;
	if let Some(properties) = schema["properties"].as_object() {
		found.extend(properties.keys().cloned());
		described = true;
	}
	for part in ["allOf", "anyOf"] {
		for schema in schema[part].as_array().into_iter().flatten() {
			names(schema, all, found)?;
			described = true;
		}
	}
	let open = schema
		.get("additionalProperties")
		.is_some_and(|more| *more != json!(false));
	(described && !open).then_some(())
}

fn is_a(value: &Value, kind: &str) -> bool {
	match kind {
		"object" => value.is_object(),
		"array" => value.is_array(),
		"string" => value.is_string(),
		"number" => value.is_number(),
		"integer" => value.is_i64() || value.is_u64(),
		"boolean" => value.is_boolean(),
		"null" => value.is_null(),
		other => panic!("unknown type {other}"),
	}
}

fn check(value: &Value, schema: &Value, all: &Value, at: &str, wrong: &mut Vec<String>) {
	if schema.get("$ref").is_some() {
		let known = resolved(schema, all);
		if known.is_null() {
			wrong.push(format!("{at}: unknown schema {}", schema["$ref"]));
			return;
		}
		return check(value, known, all, at, wrong);
	}
	if *schema == json!(false) {
		wrong.push(format!("{at}: must be absent"));
		return;
	}
	if let Some(only) = schema.get("const")
		&& only != value
	{
		wrong.push(format!("{at}: {value} is not {only}"));
	}
	if let Some(one_of) = schema["enum"].as_array()
		&& !one_of.contains(value)
	{
		wrong.push(format!("{at}: {value} is none of {one_of:?}"));
	}
	let kinds: Vec<&str> = match &schema["type"] {
		Value::String(kind) => vec![kind],
		Value::Array(kinds) => kinds.iter().filter_map(Value::as_str).collect(),
		_ => Vec::new(),
	};
	if !kinds.is_empty() && !kinds.iter().any(|kind| is_a(value, kind)) {
		wrong.push(format!("{at}: {value} is no {kinds:?}"));
		return;
	}
	for part in schema["allOf"].as_array().into_iter().flatten() {
		check(value, part, all, at, wrong);
	}
	if let Some(parts) = schema["anyOf"].as_array() {
		let tried: Vec<_> = parts
			.iter()
			.map(|part| {
				let mut wrong = Vec::new();
				check(value, part, all, at, &mut wrong);
				wrong
			})
			.collect();
		if !tried.iter().any(Vec::is_empty) {
			let least = tried.into_iter().min_by_key(Vec::len).unwrap_or_default();
			wrong.push(format!("{at}: fits none of its shapes, best: {least:?}"));
		}
	}
	if let Some(object) = value.as_object() {
		for name in schema["required"].as_array().into_iter().flatten() {
			let name = name.as_str().unwrap();
			if !object.contains_key(name) {
				wrong.push(format!("{at}: {name} is missing"));
			}
		}
		for (name, value) in object {
			let at = format!("{at}.{name}");
			if let Some(schema) = schema["properties"].get(name) {
				check(value, schema, all, &at, wrong);
			} else if let Some(schema) = schema.get("additionalProperties")
				&& schema.is_object()
			{
				check(value, schema, all, &at, wrong);
			}
		}
	}
	if let (Some(items), Some(schema)) = (value.as_array(), schema.get("items")) {
		for (index, item) in items.iter().enumerate() {
			check(item, schema, all, &format!("{at}[{index}]"), wrong);
		}
	}
}

fn assert_shape(name: &str, schema: &Value, all: &Value, value: &Value) {
	let mut wrong = Vec::new();
	check(value, schema, all, name, &mut wrong);
	let (each, item) = match (schema.get("items"), value.as_array()) {
		(Some(item), Some(values)) => (values.clone(), item),
		_ => (vec![value.clone()], schema),
	};
	let mut known = BTreeSet::new();
	if names(item, all, &mut known).is_some() {
		for name in each
			.iter()
			.filter_map(Value::as_object)
			.flat_map(|o| o.keys())
		{
			if !known.contains(name) && !EXTRA.contains(&name.as_str()) {
				wrong.push(format!("the client knows no {name}"));
			}
		}
	}
	wrong.dedup();
	assert!(wrong.is_empty(), "{name}: {wrong:#?}\n{value:#}");
}

/// `value` is what the client calls `name`. `Name[]` is a list of them.
pub(crate) fn conforms(name: &str, value: &Value) {
	let document = document();
	let all = &document["components"]["schemas"];
	assert_shape(name, &reference(name), all, value);
}

/// `value` is what the document promises for a successful `method` on `path`, which it has to know.
pub(crate) fn answers(method: &str, path: &str, value: &Value) {
	let document = document();
	let parts: Vec<_> = path.split('/').collect();
	let literal = |known: &str| {
		known
			.split('/')
			.filter(|part| !part.starts_with('{'))
			.count()
	};
	let known = document["paths"]
		.as_object()
		.unwrap()
		.iter()
		.filter(|(known, _)| {
			let known: Vec<_> = known.split('/').collect();
			known.len() == parts.len()
				&& known
					.iter()
					.zip(&parts)
					.all(|(known, part)| known.starts_with('{') || known == part)
		})
		.max_by_key(|(known, _)| literal(known))
		.and_then(|(_, methods)| methods.get(method.to_ascii_lowercase()))
		.unwrap_or_else(|| panic!("the document has no {method} {path}"));
	let schema = &known["responses"]["200"]["content"]["application/json"]["schema"];
	assert!(!schema.is_null(), "{method} {path} answers with no JSON");
	let all = &document["components"]["schemas"];
	assert_shape(&format!("{method} {path}"), schema, all, value);
}

fn references<'a>(value: &'a Value, found: &mut BTreeSet<&'a str>) {
	match value {
		Value::Object(object) => {
			found.extend(object.get("$ref").and_then(Value::as_str));
			object.values().for_each(|value| references(value, found));
		}
		Value::Array(items) => items.iter().for_each(|value| references(value, found)),
		_ => {}
	}
}

#[test]
fn every_operation_has_its_own_id_and_names_only_schemas_that_exist() {
	let document = document();
	let mut found = BTreeSet::new();
	references(&document["paths"], &mut found);
	references(&document["components"]["schemas"], &mut found);
	assert!(found.len() > 60);
	for name in found {
		let name = name.strip_prefix("#/components/schemas/").unwrap();
		assert!(
			document["components"]["schemas"].get(name).is_some(),
			"{name} is described nowhere"
		);
	}
	let mut ids = BTreeSet::new();
	for (path, methods) in document["paths"].as_object().unwrap() {
		for (method, operation) in methods.as_object().unwrap() {
			let id = operation["operationId"].as_str().unwrap();
			assert!(ids.insert(id.to_owned()), "{method} {path} repeats {id}");
			for part in path.split('/').filter_map(|part| {
				part.strip_prefix('{')
					.and_then(|part| part.strip_suffix('}'))
			}) {
				let parameters = operation["parameters"].as_array().unwrap();
				assert!(
					parameters.iter().any(|known| known["name"] == part),
					"{method} {path} does not describe {part}"
				);
			}
		}
	}
}

#[test]
fn every_property_is_an_object_because_the_client_generator_reads_no_other_schema() {
	let document = document();
	for (name, schema) in document["components"]["schemas"].as_object().unwrap() {
		for (property, shape) in schema["properties"].as_object().into_iter().flatten() {
			assert!(shape.is_object(), "{name}.{property} is {shape}");
		}
	}
}

#[test]
#[should_panic(expected = "tenant_kind")]
fn an_answer_without_a_property_that_the_client_reads_is_refused() {
	conforms("Workspace", &json!({"id": "0"}));
}
