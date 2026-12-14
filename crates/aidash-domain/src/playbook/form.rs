//! Locate a refused Playbook with the derived document schema.
//!
//! Serde refuses an unknown field, a duplicate key or a wrongly typed value,
//! but its message names no path. When the input is still valid JSON, the
//! document schema can point at every independent problem, which is what the
//! author needs in order to correct the Playbook.
use super::{Playbook, Violation};
use crate::topology::Rule;
use jsonschema::{ValidationError, Validator, error::ValidationErrorKind};
use serde_json::Value;
use std::sync::LazyLock;

static SCHEMA: LazyLock<Validator> = LazyLock::new(|| {
	let schema = schemars::schema_for!(Playbook);
	jsonschema::validator_for(schema.as_value()).expect("the derived Playbook schema is valid")
});

fn property_path(path: &str, name: &str) -> String {
	format!("{path}/{}", name.replace('~', "~0").replace('/', "~1"))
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
			// Ignore alternative variants whose discriminating key or kind tag
			// does not match. Exactly one matching branch can explain the object.
			let kind = error.instance_path.join("kind");
			let mut matches = context.iter().filter(|branch| {
				!branch.iter().any(|e| {
					(e.instance_path == kind
						&& matches!(e.kind, ValidationErrorKind::Constant { .. }))
						|| (e.instance_path == error.instance_path
							&& matches!(&e.kind, ValidationErrorKind::Required {property: Value::String(key)}
							if !matches!(key.as_str(),"id"|"why")))
				})
			});
			if let (Some(branch), None) = (matches.next(), matches.next()) {
				for e in branch {
					describe(e, out);
				}
			} else {
				out.push(Violation::new(
					Rule::Form,
					"document_variant",
					path,
					"Choose exactly one of the alternatives in the document schema and supply its required fields.",
				));
			}
		}
		_ => out.push(Violation::new(
			Rule::Form,
			"document_form",
			path,
			format!(
				"Correct this field to match the Playbook schema. {}",
				error.masked()
			),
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
		for violation in &mut errors {
			remap(violation, &value);
		}
	}
	if errors.is_empty() {
		errors.push(Violation::new(
			Rule::Form,
			"document_form",
			"",
			format!("Use the Playbook document schema. {error}"),
		));
	}
	errors
}

/// The derived schema names a Task and a seat by their position. A Playbook
/// names them by ID, so the reported path uses the ID the author wrote. A
/// document whose Task carries no readable ID keeps the positional path.
fn remap(violation: &mut Violation, document: &Value) {
	let Some(rest) = violation.path.strip_prefix("/tasks/") else {
		return;
	};
	let (index, tail) = rest.split_once('/').unwrap_or((rest, ""));
	let Some(task) = index
		.parse::<usize>()
		.ok()
		.and_then(|index| document.get("tasks").and_then(Value::as_array)?.get(index))
	else {
		return;
	};
	let Some(id) = task.get("id").and_then(Value::as_str) else {
		return;
	};
	let tail = match tail.strip_prefix("topology/participants/") {
		Some(seat_rest) => {
			let (seat_index, seat_tail) = seat_rest.split_once('/').unwrap_or((seat_rest, ""));
			let seat = seat_index
				.parse::<usize>()
				.ok()
				.and_then(|index| task.pointer("/topology/participants")?.get(index))
				.and_then(|seat| seat.get("id"))
				.and_then(Value::as_str);
			match (seat, seat_tail) {
				(Some(seat), "") => format!("topology/participants/{seat}"),
				(Some(seat), rest) => format!("topology/participants/{seat}/{rest}"),
				(None, _) => tail.to_owned(),
			}
		}
		None => tail.to_owned(),
	};
	violation.path = if tail.is_empty() {
		format!("/tasks/{id}")
	} else {
		format!("/tasks/{id}/{tail}")
	};
}
