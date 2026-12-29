//! JSON Schema validation for Tenant App `settings_schema` and Placement settings (#1658 d27, d34).
use crate::{Error, Result};
use jsonschema::{ValidationError, Validator, error::ValidationErrorKind};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One structured error returned when Placement settings fail an app's JSON Schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SettingsValidationError {
	pub path: String,
	pub code: String,
	pub message: String,
}

fn property_path(path: &str, name: &str) -> String {
	format!("{path}/{}", name.replace('~', "~0").replace('/', "~1"))
}

fn compile_settings_schema(schema: &Value) -> Result<Validator> {
	let obj = schema
		.as_object()
		.ok_or_else(|| Error::Invalid("settings_schema must be a JSON object".into()))?;
	if obj.get("type").and_then(Value::as_str) != Some("object") {
		return Err(Error::Invalid(
			"settings_schema must declare \"type\": \"object\"".into(),
		));
	}
	jsonschema::validator_for(schema)
		.map_err(|error| Error::Invalid(format!("invalid settings_schema: {error}")))
}

/// Verify that `schema` is a JSON object declaring `"type": "object"` and compiles
/// cleanly under the bundled JSON Schema validator (remote resolution disabled).
pub fn validate_settings_schema(schema: &Value) -> Result<()> {
	compile_settings_schema(schema).map(|_| ())
}

fn describe_error(error: &ValidationError<'_>, out: &mut Vec<SettingsValidationError>) {
	let path = error.instance_path.to_string();
	match &error.kind {
		ValidationErrorKind::AdditionalProperties { unexpected } => {
			for key in unexpected {
				out.push(SettingsValidationError {
					path: property_path(&path, key),
					code: "unknown_field".into(),
					message: format!("Remove the unrecognised field {key:?}."),
				});
			}
		}
		ValidationErrorKind::Required {
			property: Value::String(key),
		} => {
			out.push(SettingsValidationError {
				path: property_path(&path, key),
				code: "missing_field".into(),
				message: format!("Supply the required field {key:?}."),
			});
		}
		ValidationErrorKind::Type { .. } => out.push(SettingsValidationError {
			path,
			code: "invalid_type".into(),
			message: error.masked().to_string(),
		}),
		ValidationErrorKind::Enum { .. } => out.push(SettingsValidationError {
			path,
			code: "invalid_enum".into(),
			message: error.masked().to_string(),
		}),
		ValidationErrorKind::Constant { .. } => out.push(SettingsValidationError {
			path,
			code: "invalid_const".into(),
			message: error.masked().to_string(),
		}),
		ValidationErrorKind::AnyOf { .. } | ValidationErrorKind::OneOfNotValid { .. } => {
			out.push(SettingsValidationError {
				path,
				code: "invalid_variant".into(),
				message: error.masked().to_string(),
			});
		}
		_ => out.push(SettingsValidationError {
			path,
			code: "invalid_value".into(),
			message: error.masked().to_string(),
		}),
	}
}

/// Validate Placement `settings` against the app version's `settings_schema`,
/// returning every violation found. An empty vector means valid.
pub fn validate_placement_settings(
	schema: &Value,
	settings: &Value,
) -> Vec<SettingsValidationError> {
	let validator = match compile_settings_schema(schema) {
		Ok(validator) => validator,
		Err(error) => {
			return vec![SettingsValidationError {
				path: String::new(),
				code: "invalid_schema".into(),
				message: error.to_string(),
			}];
		}
	};
	let mut errors = Vec::new();
	for error in validator.iter_errors(settings) {
		describe_error(&error, &mut errors);
	}
	errors
}
