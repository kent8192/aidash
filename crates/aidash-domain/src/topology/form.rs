//! Serde preserves duplicate-key and integer syntax errors. When it cannot
//! construct the document, its derived schema can still locate independent
//! problems across the rest of a syntactically valid JSON document.
use super::{Rule, Topology, Violation};
use jsonschema::{ValidationError, Validator, error::ValidationErrorKind};
use serde_json::Value;
use std::sync::LazyLock;

static SCHEMA: LazyLock<Validator> = LazyLock::new(|| {
	let schema = schemars::schema_for!(Topology);
	jsonschema::validator_for(schema.as_value()).expect("derived Topology schema is valid")
});

fn property_path(path: &str, name: &str) -> String {
	format!("{path}/{}", name.replace('~', "~0").replace('/', "~1"))
}

/// Whether `e` concerns the same value as the alternatives `of` chooses between.
fn at(e: &ValidationError<'_>, of: &ValidationError<'_>) -> bool {
	e.instance_path == of.instance_path
}

fn describe(error: &ValidationError<'_>, out: &mut Vec<Violation>) {
	let path = error.instance_path.to_string();
	match &error.kind {
		ValidationErrorKind::AdditionalProperties { unexpected } => {
			for key in unexpected {
				out.push(Violation::new(
					Rule::Form,
					"unknown_field",
					property_path(&path, key),
					format!("Remove the unrecognised field {key:?}."),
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
			let typed: Vec<_> = context
				.iter()
				.filter(|branch| {
					!branch
						.iter()
						.any(|e| at(e, error) && matches!(e.kind, ValidationErrorKind::Type { .. }))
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
					describe(e, out);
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

/// Name each field of `value` that does not fit the Topology schema.
pub(super) fn explain(value: &Value) -> Vec<Violation> {
	let mut errors = Vec::new();
	for e in SCHEMA.iter_errors(value) {
		describe(&e, &mut errors);
	}
	errors
}

pub(super) fn errors(input: &str, error: serde_json::Error) -> Vec<Violation> {
	let mut errors = Vec::new();
	if error.is_data()
		&& let Ok(value) = serde_json::from_str::<Value>(input)
	{
		errors = explain(&value);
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
