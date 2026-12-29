//! Checks of a model's tool-call arguments.
//!
//! An argument that is missing or has the wrong type makes the call a Rejected Call: the
//! model gets an error naming the field and the Run goes on (#1165). The error names where
//! the problem is and what the schema expects. A schema error never repeats the argument's
//! value, which may be long; a typed read (`parse`) reports serde's message, which may quote
//! a short scalar the model itself sent.
use crate::{Error, Result};
use jsonschema::{
	Keyword, ValidationError,
	error::{TypeKind, ValidationErrorKind as Kind},
	paths::{LazyLocation, Location},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;

/// Check a call to `tool` against the schema the model was shown, before any other check reads
/// its arguments. A schema that does not compile is left to the tool's own check, so this never
/// refuses a call that the tool itself would accept.
pub fn check_call_arguments(tool: &str, schema: &Value, input: &Value) -> Result<()> {
	// Argument text that was not a JSON object (#1193) has nothing a schema could check.
	if let Some(message) = aidash_domain::provider::unparsed_arguments(input) {
		return Err(Error::Invalid(message.to_owned()));
	}
	if let Some(paths) = input.get(aidash_domain::provider::NUL_ARGUMENTS_MARKER) {
		let fields = paths
			.as_array()
			.map(|paths| {
				paths
					.iter()
					.filter_map(Value::as_str)
					.collect::<Vec<_>>()
					.join(", ")
			})
			.filter(|fields| !fields.is_empty())
			.unwrap_or_else(|| "the arguments".into());
		return Err(Error::Invalid(format!(
			"invalid arguments: {fields} contains a NUL character (U+0000), which cannot be stored or passed to a process. Remove the NUL and call the tool again; for a shell argument write the two characters \\0 instead."
		)));
	}
	// Only the isolated legacy Run schema requires a private reading.
	let isolated = schema["required"]
		.as_array()
		.is_some_and(|fields| fields.iter().any(|f| f == "independent_reading"));
	super::conductor::check_admission(tool, input, isolated)?;
	let Ok(validator) = jsonschema::validator_for(schema) else {
		return Ok(());
	};
	validator.validate(input).map_err(|error| {
		// A call that breaks a selector rule says what the tool needs, not which branch of
		// the rule failed (#1420, #1422).
		Error::Invalid(
			selector_error(tool, schema, input).unwrap_or_else(|| argument_error(&error)),
		)
	})
}

/// How many of a selector rule's alternatives a call must satisfy.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Selection {
	/// One or more (`anyOf`).
	AnyOf,
	/// Exactly one (`oneOf`).
	ExactlyOne,
}

impl Selection {
	fn keyword(self) -> &'static str {
		match self {
			Self::AnyOf => "anyOf",
			Self::ExactlyOne => "oneOf",
		}
	}
}

/// The alternatives of a tool that needs one of several selectors. An alternative is the
/// set of fields that must all be given together.
fn selector_alternatives(
	operation: &str,
) -> Option<(Selection, &'static [&'static [&'static str]])> {
	Some(match operation {
		"file_read" => (
			Selection::AnyOf,
			&[&["path"], &["drive"], &["file_id"], &["attachment_id"]],
		),
		"thread_search" | "workspace_search" => (Selection::ExactlyOne, &[&["query"], &["image"]]),
		// Batch mode, or one attachment (see the Configurator's `reference_upload`).
		"reference_upload" => (
			Selection::AnyOf,
			&[
				&["files"],
				&[
					"thread",
					"filename",
					"media_type",
					"idempotency_key",
					"data",
				],
			],
		),
		// A call with none of these changes nothing.
		"data_protection_set" => (
			Selection::AnyOf,
			&[
				&["level"],
				&["allow_keyless_endpoints"],
				&["forbid_keyless_endpoints"],
				&["allow_plan_connections"],
				&["forbid_plan_connections"],
				&["policy"],
			],
		),
		_ => return None,
	})
}

/// A field counts as given only when its value is not null.
fn given_alternative(fields: &[&str]) -> Value {
	serde_json::json!({
		"required": fields,
		"properties": fields
			.iter()
			.map(|field| ((*field).to_owned(), serde_json::json!({"not": {"type": "null"}})))
			.collect::<serde_json::Map<_, _>>(),
	})
}

/// A handoff may omit both fields. An addressed reply has a single destination
/// even when one of the two addresses would otherwise be usable.
pub(super) fn work_return_address_error(input: &Value) -> Option<&'static str> {
	let question = &input["question"];
	if !question.is_null() && !input["request_id"].is_null() {
		return Some(
			"The call gives two reply addresses: request_id, which answers an ordinary Ask, and question, which answers a receiving Node question.",
		);
	}
	question["request"].as_str().filter(|id| id.starts_with("req-")).map(|_|
		"question.request holds the identifier of an ordinary Ask, which request_id answers. Only a receiving Node question has a UUID in question.request."
	)
}

/// Add the selector rule of `operation` to the top level of the model-facing `parameters`.
/// The rule lives in the schema the model is shown, not in a Registry declaration, so no tool
/// version changes. An alternative naming a field the schema does not declare is left out,
/// and a schema that already has the rule's keyword is left alone.
pub fn with_selector_rule(operation: &str, parameters: &mut Value) {
	if operation == "work_return"
		&& parameters["properties"]["request_id"].is_object()
		&& parameters["properties"]["question"].is_object()
		&& parameters.get("not").is_none()
	{
		// JSON Schema's UUID format can be annotation-only. Exclude the
		// local Ask prefix explicitly, including for pinned core schemas.
		parameters["not"] = serde_json::json!({"anyOf": [
			given_alternative(&["request_id", "question"]),
			{"required": ["question"], "properties": {"question": {
				"type": "object", "required": ["request"],
				"properties": {"request": {"type": "string", "pattern": "^req-"}}
			}}}
		]});
		parameters["properties"]["request_id"]["description"] = serde_json::json!(
			"For an ordinary Ask copy its current request_id (req-…) here and set question to null. Use null for a receiving Node question."
		);
		parameters["properties"]["question"]["description"] = serde_json::json!(
			"Only for an open question from a receiving Node. Copy its exact task, grant and request UUIDs. Use null for an ordinary Ask."
		);
		return;
	}
	let Some((selection, alternatives)) = selector_alternatives(operation) else {
		return;
	};
	let Some(properties) = parameters.get("properties").and_then(Value::as_object) else {
		return;
	};
	let rule = alternatives
		.iter()
		.filter(|fields| fields.iter().all(|field| properties.contains_key(*field)))
		.map(|fields| given_alternative(fields))
		.collect::<Vec<_>>();
	if rule.is_empty() || parameters.get(selection.keyword()).is_some() {
		return;
	}
	parameters[selection.keyword()] = Value::Array(rule);
	if operation == "file_read"
		&& parameters.get("not").is_none()
		&& let Some(conflicts) = drive_conflicts(parameters)
	{
		parameters["not"] = conflicts;
	}
}

const DRIVE_CONFLICTS: [&str; 4] = ["scope", "path", "file_id", "attachment_id"];

/// A managed Drive read already selects a file. Other kinds of read may
/// still pair a selector with its scope, e.g. a Reference Document ID.
fn drive_conflicts(schema: &Value) -> Option<Value> {
	let fields = schema.get("properties")?.as_object()?;
	fields.get("drive")?;
	let pairs = DRIVE_CONFLICTS
		.iter()
		.filter(|field| fields.contains_key(**field))
		.map(|field| given_alternative(&["drive", field]))
		.collect::<Vec<_>>();
	(!pairs.is_empty()).then(|| serde_json::json!({"anyOf": pairs}))
}

/// Read a selector rule back from a schema; `None` for any other top-level `anyOf` or `oneOf`.
fn read_selector_rule(schema: &Value) -> Option<(Selection, Vec<Vec<&str>>)> {
	let (selection, alternatives) = [Selection::AnyOf, Selection::ExactlyOne]
		.into_iter()
		.find_map(|selection| Some((selection, schema.get(selection.keyword())?.as_array()?)))?;
	let not_null = serde_json::json!({"not": {"type": "null"}});
	let alternatives = alternatives
		.iter()
		.map(|alternative| {
			let required = alternative
				.get("required")?
				.as_array()?
				.iter()
				.map(Value::as_str)
				.collect::<Option<Vec<_>>>()?;
			let properties = alternative.get("properties")?.as_object()?;
			(!required.is_empty()
				&& properties.len() == required.len()
				&& required
					.iter()
					.all(|field| properties.get(*field) == Some(&not_null)))
			.then_some(required)
		})
		.collect::<Option<Vec<_>>>()?;
	(!alternatives.is_empty()).then_some((selection, alternatives))
}

fn list(items: &[String], last: &str) -> String {
	match items {
		[] => String::new(),
		[only] => only.clone(),
		[head @ .., tail] => format!("{} {last} {tail}", head.join(", ")),
	}
}

/// The message for a call that breaks the schema's selector rule, built from the rule itself.
/// `None` when the schema has no selector rule or the call satisfies it.
fn selector_error(tool: &str, schema: &Value, input: &Value) -> Option<String> {
	if tool == "work_return"
		&& let Some(message) = work_return_address_error(input)
	{
		return Some(message.into());
	}
	let (selection, alternatives) = read_selector_rule(schema)?;
	let object = input.as_object()?;
	let given = |field: &str| object.get(field).is_some_and(|value| !value.is_null());
	// Compare the generated rule so a bound alias gets the same correction.
	if given("drive")
		&& DRIVE_CONFLICTS.iter().any(|field| given(field))
		&& schema
			.get("not")
			.is_some_and(|rule| drive_conflicts(schema).as_ref() == Some(rule))
	{
		return Some("invalid arguments: for a Drive read, set drive and leave scope, path, file_id and attachment_id null. Only file_search uses scope = drive.".into());
	}
	let satisfied = alternatives
		.iter()
		.filter(|fields| fields.iter().all(|field| given(field)))
		.count();
	let broken = match selection {
		Selection::AnyOf => satisfied == 0,
		Selection::ExactlyOne => satisfied != 1,
	};
	if !broken {
		return None;
	}
	let described = alternatives
		.iter()
		.map(|fields| match fields.as_slice() {
			[only] => (*only).to_owned(),
			many => format!(
				"all of {}",
				list(
					&many
						.iter()
						.map(|field| (*field).to_owned())
						.collect::<Vec<_>>(),
					"and"
				)
			),
		})
		.collect::<Vec<_>>();
	let needs = match selection {
		Selection::AnyOf => format!("one of {}", list(&described, "or")),
		Selection::ExactlyOne => format!("exactly one of {}", list(&described, "or")),
	};
	let mut present = Vec::new();
	for field in alternatives.iter().flatten() {
		if given(field) && !present.contains(&(*field).to_owned()) {
			present.push((*field).to_owned());
		}
	}
	let had = match (present.len(), selection) {
		(0, _) => "none".to_owned(),
		(2, Selection::ExactlyOne) if satisfied > 1 => "both".to_owned(),
		(_, Selection::ExactlyOne) if satisfied > 1 => format!("all of {}", list(&present, "and")),
		_ => format!("only {}", list(&present, "and")),
	};
	Some(format!(
		"invalid arguments: {tool} needs {needs}; the call had {had}"
	))
}

/// Strict callers send null for every omitted optional property. Keep required
/// properties and payloads without a declared object shape intact.
pub(super) fn nullable_optional_properties(schema: &mut Value) {
	let required = schema["required"].as_array().cloned().unwrap_or_default();
	if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
		for (name, field) in properties {
			nullable_optional_properties(field);
			if !required
				.iter()
				.any(|key| key.as_str() == Some(name.as_str()))
			{
				let original = field.take();
				*field = serde_json::json!({"anyOf": [original, {"type": "null"}]});
			}
		}
	}
	if let Some(items) = schema.get_mut("items") {
		nullable_optional_properties(items);
	}
}

pub(super) fn omit_optional_placeholders(schema: &Value, input: &mut Value) {
	if let (Some(properties), Some(object)) =
		(schema["properties"].as_object(), input.as_object_mut())
	{
		object.retain(|name, value| {
			let Some(field) = properties.get(name) else {
				return true;
			};
			let required = schema["required"]
				.as_array()
				.is_some_and(|keys| keys.iter().any(|key| key.as_str() == Some(name.as_str())));
			if !required {
				let optional_uuid = field["format"] == "uuid";
				let empty_invalid = optional_uuid
					|| field["minLength"]
						.as_u64()
						.is_some_and(|minimum| minimum > 0);
				if (value.is_null()
					&& jsonschema::validator_for(field).is_ok_and(|schema| !schema.is_valid(value)))
					|| (value.as_str() == Some("") && empty_invalid)
					|| (optional_uuid
						&& value
							.as_str()
							.is_some_and(|s| uuid::Uuid::parse_str(s).is_ok_and(|id| id.is_nil())))
				{
					return false;
				}
			}
			omit_optional_placeholders(field, value);
			true
		});
	} else if let Some(items) = input.as_array_mut() {
		for item in items {
			omit_optional_placeholders(&schema["items"], item);
		}
	}
}

/// Validate arguments against a tool's own schema. A schema that does not compile refuses
/// the call.
pub(crate) fn validate_arguments(schema: &Value, input: &Value) -> Result<()> {
	jsonschema::validator_for(schema)
		.map_err(|error| Error::Invalid(error.to_string()))?
		.validate(input)
		.map_err(|error| Error::Invalid(argument_error(&error)))
}

/// Read typed arguments. A missing or mistyped field is a Rejected Call, not a failure of
/// the Run.
pub(crate) fn parse<T: DeserializeOwned>(value: Value) -> Result<T> {
	serde_json::from_value(value)
		.map_err(|error| Error::Invalid(format!("invalid arguments: {error}")))
}

/// Diagnose typed memory inputs the JSON Schema accepted. Schemars emits Rust
/// formats as annotations, so ordinary schema validation accepts values such
/// as 1.0 for an i64. Serde errors inside tagged changes can omit the field.
#[allow(clippy::result_large_err)] // jsonschema's `with_keyword` fixes the factory's error type.
pub(super) fn parse_memory_arguments<T: DeserializeOwned>(
	schema: &Value,
	input: &Value,
) -> Result<T> {
	T::deserialize(input).map_err(|error| {
		let validator = jsonschema::options()
			.with_keyword("format", |_, format, path| {
				Ok(Box::new(MemoryArgumentFormat {
					format: format.as_str().unwrap_or_default().to_owned(),
					path,
				}))
			})
			.build(schema);
		let message = validator
			.ok()
			.and_then(|validator| validator.validate(input).err())
			.map_or_else(
				|| format!("invalid arguments: {error}"),
				|error| argument_error(&error),
			);
		Error::Invalid(message)
	})
}

struct MemoryArgumentFormat {
	format: String,
	path: Location,
}

impl Keyword for MemoryArgumentFormat {
	fn validate<'a>(
		&self,
		instance: &'a Value,
		location: &LazyLocation,
	) -> std::result::Result<(), ValidationError<'a>> {
		if self.is_valid(instance) {
			return Ok(());
		}
		Err(ValidationError::custom(
			self.path.clone(),
			location.into(),
			instance,
			format!("expected a valid {}", self.format),
		))
	}

	fn is_valid(&self, instance: &Value) -> bool {
		match self.format.as_str() {
			"int64" => i64::deserialize(instance).is_ok(),
			"uint64" => u64::deserialize(instance).is_ok(),
			"uint" => usize::deserialize(instance).is_ok(),
			"uuid" => uuid::Uuid::deserialize(instance).is_ok(),
			"date-time" => chrono::DateTime::<chrono::Utc>::deserialize(instance).is_ok(),
			_ => true,
		}
	}
}

fn argument_error(error: &ValidationError<'_>) -> String {
	let path = error.instance_path.as_str();
	let path = if path.is_empty() { "/" } else { path };
	let problem = match &error.kind {
		Kind::Type { kind } => {
			let expected = match kind {
				TypeKind::Single(kind) => kind.to_string(),
				TypeKind::Multiple(kinds) => kinds
					.iter()
					.map(|kind| kind.to_string())
					.collect::<Vec<_>>()
					.join(" or "),
			};
			format!("expected {expected}, got {}", json_type(&error.instance))
		}
		Kind::Required { property } => format!("missing required property {property}"),
		Kind::AdditionalProperties { unexpected } => {
			format!("unexpected properties {}", unexpected.join(", "))
		}
		Kind::Enum { options } => format!("expected one of {options}"),
		Kind::Constant { expected_value } => format!("expected {expected_value}"),
		Kind::MinLength { limit } => format!("expected at least {limit} characters"),
		Kind::MaxLength { limit } => format!("expected at most {limit} characters"),
		Kind::MinItems { limit } => format!("expected at least {limit} items"),
		Kind::MaxItems { limit } => format!("expected at most {limit} items"),
		Kind::MinProperties { limit } => format!("expected at least {limit} properties"),
		Kind::MaxProperties { limit } => format!("expected at most {limit} properties"),
		Kind::Minimum { limit } => format!("expected at least {limit}"),
		Kind::Maximum { limit } => format!("expected at most {limit}"),
		Kind::ExclusiveMinimum { limit } => format!("expected more than {limit}"),
		Kind::ExclusiveMaximum { limit } => format!("expected less than {limit}"),
		Kind::Pattern { pattern } => format!("expected a string matching {pattern}"),
		Kind::Format { format } => format!("expected a valid {format}"),
		Kind::Custom { message } => message.clone(),
		Kind::AnyOf { context } | Kind::OneOfNotValid { context }
			if let Some(detail) = union_error(error.instance_path.as_str(), context) =>
		{
			return detail;
		}
		_ => format!("does not match the schema at {}", error.schema_path),
	};
	format!("invalid arguments: {path}: {problem}")
}

fn union_error(path: &str, branches: &[Vec<ValidationError<'_>>]) -> Option<String> {
	// A branch for a different type or tag cannot explain a field in the
	// supplied variant. Nested type or tag errors belong to that variant.
	let mut matching = branches.iter().filter(|errors| {
		!errors.iter().any(|error| {
			let field = error.instance_path.as_str();
			match error.kind {
				Kind::Type { .. } => field == path,
				Kind::Constant { .. } => field
					.strip_prefix(path)
					.and_then(|suffix| suffix.strip_prefix('/'))
					.is_some_and(|suffix| !suffix.contains('/')),
				_ => false,
			}
		})
	});
	if let Some(errors) = matching.next()
		&& matching.next().is_none()
	{
		return errors.first().map(argument_error);
	}

	// A missing tag is required by every variant. Report the shared field
	// without choosing any of the competing variant-specific fields.
	let first = branches.first()?;
	for error in first {
		let Kind::Required { property } = &error.kind else {
			continue;
		};
		if branches.iter().skip(1).all(|branch| {
			branch.iter().any(|other| {
				other.instance_path == error.instance_path
					&& matches!(&other.kind, Kind::Required { property: other } if other == property)
			})
		}) {
			return Some(argument_error(error));
		}
	}

	// When every variant refused the same tag, list its accepted values.
	let (tag, _) = first.iter().find_map(|error| match &error.kind {
		Kind::Constant { expected_value } => Some((&error.instance_path, expected_value)),
		_ => None,
	})?;
	let allowed = branches
		.iter()
		.map(|branch| {
			branch.iter().find_map(|error| match &error.kind {
				Kind::Constant { expected_value } if &error.instance_path == tag => {
					Some(expected_value.to_string())
				}
				_ => None,
			})
		})
		.collect::<Option<Vec<_>>>()?;
	Some(format!(
		"invalid arguments: {tag}: expected one of {}",
		allowed.join(", ")
	))
}

fn json_type(value: &Value) -> &'static str {
	match value {
		Value::Null => "null",
		Value::Bool(_) => "boolean",
		Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
		Value::Number(_) => "number",
		Value::String(_) => "string",
		Value::Array(_) => "array",
		Value::Object(_) => "object",
	}
}
