//! Serde preserves duplicate-key and integer syntax errors. When it cannot
//! construct the document, its derived schema can still locate independent
//! problems across the rest of a syntactically valid JSON document.
use super::{Rule, Topology, Violation, task_plan::Change, task_plan::TaskPlan};
use jsonschema::{ValidationError, Validator, error::ValidationErrorKind};
use schemars::JsonSchema;
use serde_json::Value;
use std::sync::LazyLock;

/// A derived JSON Schema and the validator built from that very document, so
/// what the Conductor is shown is what the checks apply.
pub(super) struct Explainer {
	schema: Value,
	validator: Validator,
}

impl Explainer {
	fn of<T: JsonSchema>() -> Self {
		let schema =
			serde_json::to_value(schemars::schema_for!(T)).expect("a derived schema serialises");
		let validator =
			jsonschema::validator_for(&schema).expect("a derived document schema is valid");
		Self { schema, validator }
	}

	pub(super) fn schema(&self) -> &Value {
		&self.schema
	}

	/// Name each field of `value` that does not fit the schema.
	pub(super) fn explain(&self, value: &Value, errors: &mut Vec<Violation>) {
		let mut fields = Vec::new();
		for e in self.validator.iter_errors(value) {
			describe(&self.schema, &e, &mut fields);
		}
		// Preserve independent schema errors alongside specific Topology repairs.
		let repaired: std::collections::BTreeSet<_> = errors
			.iter()
			.flat_map(|v| [Some(v.path.as_str()), v.path.strip_suffix("/control")])
			.flatten()
			.collect();
		fields.retain(|v| !repaired.contains(v.path.as_str()));
		errors.extend(fields);
	}
}

pub(super) static TOPOLOGY: LazyLock<Explainer> = LazyLock::new(Explainer::of::<Topology>);
pub(super) static TASK_PLAN: LazyLock<Explainer> = LazyLock::new(Explainer::of::<TaskPlan>);
pub(super) static CHANGE: LazyLock<Explainer> = LazyLock::new(Explainer::of::<Change>);

/// The schema node at the end of `path`, following each `$ref` met on the way.
fn schema_at<'a>(root: &'a Value, path: &[String]) -> Option<&'a Value> {
	let follow = |node: &'a Value| -> Option<&'a Value> {
		match node.get("$ref").and_then(Value::as_str) {
			Some(target) => root.pointer(target.strip_prefix('#')?),
			None => Some(node),
		}
	};
	let mut node = root;
	for segment in path {
		node = if segment == "$ref" {
			follow(node)?
		} else {
			let node = if node.get(segment).is_some() {
				node
			} else {
				follow(node)?
			};
			node.get(segment)
				.or_else(|| node.get(segment.parse::<usize>().ok()?))?
		};
	}
	Some(node)
}

/// The fields the object schema holding the `additionalProperties` keyword at
/// `schema_path` accepts, required ones first.
fn accepted_fields(root: &Value, schema_path: &str) -> Vec<String> {
	let mut path: Vec<String> = schema_path
		.split('/')
		.skip(1)
		.map(|segment| segment.replace("~1", "/").replace("~0", "~"))
		.collect();
	path.pop();
	let Some(object) = schema_at(root, &path) else {
		return Vec::new();
	};
	let required: Vec<&str> = object
		.get("required")
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.filter_map(Value::as_str)
		.collect();
	let mut fields: Vec<String> = required.iter().map(|name| (*name).to_owned()).collect();
	if let Some(properties) = object.get("properties").and_then(Value::as_object) {
		fields.extend(
			properties
				.keys()
				.filter(|name| !required.contains(&name.as_str()))
				.cloned(),
		);
	}
	fields
}

fn property_path(path: &str, name: &str) -> String {
	format!("{path}/{}", name.replace('~', "~0").replace('/', "~1"))
}

fn shape_removed(path: &str) -> Violation {
	Violation::new(
		Rule::Form,
		"shape_removed",
		format!("{path}/shape"),
		"Topologies no longer name a shape. Remove `shape` and write the structure as `threads`; declare each intended cycle with a Back Pass in `back`, and bind Work Queues with `load_balancing[].members`.",
	)
}

/// Whether `e` concerns the same value as the alternatives `of` chooses between.
fn at(e: &ValidationError<'_>, of: &ValidationError<'_>) -> bool {
	e.instance_path == of.instance_path
}

fn describe(root: &Value, error: &ValidationError<'_>, out: &mut Vec<Violation>) {
	let path = error.instance_path.to_string();
	match &error.kind {
		ValidationErrorKind::AdditionalProperties { unexpected } => {
			let accepted = accepted_fields(root, &error.schema_path.to_string());
			for key in unexpected {
				let message = if accepted.is_empty() {
					format!("Remove the unrecognised field {key:?}.")
				} else {
					format!(
						"Remove the unrecognised field {key:?}. This object accepts: {}.",
						accepted.join(", ")
					)
				};
				out.push(Violation::new(
					Rule::Form,
					"unknown_field",
					property_path(&path, key),
					message,
				));
			}
		}
		ValidationErrorKind::Required {
			property: Value::String(key),
		} => {
			out.push(Violation::new(
				Rule::Form,
				"missing_field",
				property_path(&path, key),
				format!("Supply the required field {key:?}."),
			));
		}
		ValidationErrorKind::AnyOf { context } | ValidationErrorKind::OneOfNotValid { context } => {
			// An alternative of another JSON type (the `null` of an optional
			// field, the string shorthand of an object) is not what the author
			// wrote, so it never explains the error.
			// Append and Edit have the same fields, as do File and ReadBack.
			// Their operation or kind tag tells us which branch explains the error.
			let operation = error.instance_path.join("operation");
			let kind = error.instance_path.join("kind");
			let typed: Vec<_> = context
				.iter()
				.filter(|branch| {
					!branch.iter().any(|e| {
						(at(e, error) && matches!(e.kind, ValidationErrorKind::Type { .. }))
							|| ((e.instance_path == operation || e.instance_path == kind)
								&& matches!(e.kind, ValidationErrorKind::Constant { .. }))
					})
				})
				.collect();
			// Among objects, an alternative whose discriminating key is absent
			// is another variant. When that leaves nothing, the one remaining
			// object alternative is the author's, missing a required field.
			let keyed: Vec<_> = typed
				.iter()
				.copied()
				.filter(|branch| {
					!branch.iter().any(|e| {
						at(e, error)
							&& matches!(&e.kind, ValidationErrorKind::Required {property: Value::String(key)}
                    if !matches!(key.as_str(),"id"|"why"))
					})
				})
				.collect();
			let chosen = match (keyed.as_slice(), typed.as_slice()) {
				([branch], _) | ([], [branch]) => Some(*branch),
				_ => None,
			};
			if let Some(branch) = chosen {
				for e in branch {
					describe(root, e, out);
				}
			} else {
				out.push(Violation::new(Rule::Form,"document_variant",path,"Choose exactly one of the alternatives in the document schema and supply its required fields."));
			}
		}
		_ => out.push(Violation::new(
			Rule::Form,
			"document_form",
			path,
			format!("Correct this field to match the schema. {}", error.masked()),
		)),
	}
}

/// Prefer the actionable repair over an unknown property or an invalid enum.
pub(super) fn topology_repairs(document: &Value, prefix: &str, errors: &mut Vec<Violation>) {
	if document.get("shape").is_some() {
		errors.push(shape_removed(prefix));
	}
	for (i, thread) in document["threads"]
		.as_array()
		.into_iter()
		.flatten()
		.enumerate()
	{
		for (j, back) in thread["back"].as_array().into_iter().flatten().enumerate() {
			if back["rounds"].is_null()
				&& back.get("control").is_some_and(|c| c != "break_continue")
			{
				errors.push(unbounded_without_break(format!(
					"{prefix}/threads/{i}/back/{j}/control"
				)));
			}
		}
	}
}

pub(super) fn unbounded_without_break(path: String) -> Violation {
	Violation::new(
		Rule::Cycles,
		"unbounded_without_break",
		path,
		"Use break_continue for a Back Pass without a round count.",
	)
}

pub(super) fn errors(input: &str, error: serde_json::Error) -> Vec<Violation> {
	let mut errors = Vec::new();
	if let Ok(value) = serde_json::from_str::<Value>(input) {
		topology_repairs(&value, "", &mut errors);
		TOPOLOGY.explain(&value, &mut errors);
	}
	if errors.is_empty() {
		errors.push(Violation::new(
			Rule::Form,
			"document_form",
			"",
			format!("Use the Topology document schema. {error}"),
		));
	}
	errors
}
