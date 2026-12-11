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

fn describe(error: &ValidationError<'_>, out: &mut Vec<Violation>) {
	let path = error.instance_path.to_string();
	match &error.kind {
		ValidationErrorKind::AdditionalProperties { unexpected } => {
			for key in unexpected {
				if path.is_empty() && key == "shape" {
					out.push(Violation::new(
						Rule::Form,
						"shape_removed",
						"/shape",
						"Topologies no longer name a shape. Remove `shape` and write the structure as `threads`; declare each intended cycle with a Back Pass in `back`, and bind Work Queues with `load_balancing[].members`.",
					));
					continue;
				}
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
			// Ignore alternative variants whose discriminating key is absent.
			// Exactly one matching branch can explain the author's object.
			let mut matches = context.iter().filter(|branch| {
				!branch.iter().any(|e| {
					if e.instance_path != error.instance_path {
						return false;
					}
					matches!(&e.kind, ValidationErrorKind::Required {property: Value::String(key)}
                    if !matches!(key.as_str(),"id"|"why"))
				})
			});
			if let (Some(branch), None) = (matches.next(), matches.next()) {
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

pub(super) fn errors(input: &str, error: serde_json::Error) -> Vec<Violation> {
	let mut errors = Vec::new();
	if error.is_data()
		&& let Ok(value) = serde_json::from_str::<Value>(input)
	{
		for e in SCHEMA.iter_errors(&value) {
			describe(&e, &mut errors);
		}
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
