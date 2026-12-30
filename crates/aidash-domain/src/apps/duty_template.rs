//! Duty templates an app version carries (#1658 decision 1, #1868 decision 15):
//! a Duty with its triggers and blanks for parameters. An app asks the
//! dashboard to open one with the blanks filled in; a person reads the result
//! and creates the Duty as themselves. A template never carries an Agent, a
//! Requester or a secret, and one that names an unknown blank is refused where
//! its package is read.
use super::AppManifest;
use crate::{
	Error, Result,
	duties::{
		Definition,
		events::{CreateTrigger, TriggerKind},
	},
	nodes::NodeName,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use uuid::Uuid;

/// The blank every template has: the Node its Duty works in.
const NODE: &str = "node";
/// Stands for the Node while a template is only tried out.
const SAMPLE_NODE: &str = "able-oak-abcd1234";
/// The blank a trigger with `for_each` has: the item it is made for.
const ITEM: &str = "item";
/// The longest text one parameter takes, in characters.
const TEXT_MAX: usize = 1_024;
/// The most ids one list takes, and so the most triggers one Duty gets.
const LIST_MAX: usize = 500;

/// A Duty with blanks, as an app package file holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppDutyTemplate {
	pub id: String,
	pub version: String,
	/// What the dashboard calls it.
	pub name: String,
	/// What the Duty does, in words for whoever creates it.
	pub description: String,
	/// The blanks an app fills in, besides `node`.
	#[serde(default)]
	pub parameters: BTreeMap<String, TemplateParameter>,
	/// A Duty definition without its Agent. A string that is exactly `${name}`
	/// becomes the parameter's value; elsewhere `${name}` is its text.
	/// `${tool:name}` is this version's bundled Script tool. In the code of a
	/// Python script only `${name:json}`, a literal, is filled in.
	pub duty: Value,
	#[serde(default)]
	pub triggers: Vec<TemplateTrigger>,
}

/// One blank of a template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TemplateParameter {
	Text {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		default: Option<String>,
		/// The only values it takes, if it names any.
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		options: Vec<String>,
	},
	Integer {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		default: Option<i64>,
		minimum: i64,
		maximum: i64,
	},
	/// Ids separated by commas. A long list goes on in `name_2`, `name_3`, …
	UuidList,
}

/// A Duty Trigger a template sets up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TemplateTrigger {
	/// A `uuid_list` parameter: one trigger for each id, which is `${item}`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub for_each: Option<String>,
	/// The trigger, as a person would create it.
	pub trigger: Value,
}

/// A template with its blanks filled in. The Duty still needs an Agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DutyDraft {
	pub template_id: String,
	pub template_version: String,
	pub name: String,
	pub description: String,
	pub node: String,
	pub definition: Definition,
	pub triggers: Vec<CreateTrigger>,
}

/// The values of the blanks, by name.
type Blanks = BTreeMap<String, Value>;

impl TemplateParameter {
	fn read(&self, name: &str, given: &mut BTreeMap<String, String>) -> Result<Value> {
		let refuse = |why: String| Err(Error::Invalid(format!("parameter {name:?} {why}")));
		let value = given.remove(name);
		match self {
			Self::Text { default, options } => {
				let Some(value) = value.or_else(|| default.clone()) else {
					return refuse("is missing".into());
				};
				if value.chars().count() > TEXT_MAX || value.chars().any(char::is_control) {
					return refuse(format!(
						"takes up to {TEXT_MAX} characters without control characters"
					));
				}
				if !options.is_empty() && !options.contains(&value) {
					return refuse(format!("must be one of {}", options.join(", ")));
				}
				Ok(value.into())
			}
			Self::Integer {
				default,
				minimum,
				maximum,
			} => {
				let number = match value {
					Some(text) => text.parse::<i64>().ok(),
					None if default.is_none() => return refuse("is missing".into()),
					None => *default,
				};
				match number {
					Some(number) if (*minimum..=*maximum).contains(&number) => Ok(number.into()),
					_ => refuse(format!(
						"must be a whole number from {minimum} to {maximum}"
					)),
				}
			}
			Self::UuidList => {
				let mut ids: Vec<Value> = Vec::new();
				let mut chunk = value;
				let mut next = 2;
				while let Some(text) = chunk {
					for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
						let Ok(id) = Uuid::parse_str(part) else {
							return refuse(format!("holds {part:?}, which is not an id"));
						};
						let id = Value::from(id.to_string());
						if !ids.contains(&id) {
							ids.push(id);
						}
					}
					chunk = given.remove(&format!("{name}_{next}"));
					next += 1;
				}
				if ids.len() > LIST_MAX {
					return refuse(format!("takes up to {LIST_MAX} ids"));
				}
				Ok(ids.into())
			}
		}
	}

	/// A value it takes, to try the template with before anyone fills it in.
	fn sample(&self) -> Value {
		match self {
			Self::Text { default, options } => default
				.clone()
				.or_else(|| options.first().cloned())
				.unwrap_or_else(|| "sample".into())
				.into(),
			Self::Integer {
				default, minimum, ..
			} => default.unwrap_or(*minimum).into(),
			Self::UuidList => vec![Value::from(Uuid::nil().to_string())].into(),
		}
	}

	fn check(&self, name: &str) -> Result<()> {
		let valid = match self {
			Self::Text { default, options } => {
				options.is_empty() || default.as_ref().is_none_or(|value| options.contains(value))
			}
			Self::Integer {
				default,
				minimum,
				maximum,
			} => {
				minimum <= maximum
					&& default.is_none_or(|value| (*minimum..=*maximum).contains(&value))
			}
			Self::UuidList => true,
		};
		let named = !name.is_empty()
			&& name
				.chars()
				.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
			&& name != NODE
			&& name != ITEM;
		if valid && named {
			Ok(())
		} else {
			Err(Error::Invalid(format!(
				"parameter {name:?} has a reserved or malformed name, or a default it refuses"
			)))
		}
	}
}

impl AppDutyTemplate {
	/// Reads every template of `manifest`'s package; `file` gives a file's text.
	pub fn read_all(
		manifest: &AppManifest,
		file: impl Fn(&str) -> Result<String>,
	) -> Result<Vec<Self>> {
		manifest
			.duty_templates
			.iter()
			.map(|template| {
				Self::read(
					manifest,
					&template.id,
					&template.version,
					&file(&template.path)?,
				)
			})
			.collect()
	}

	/// Reads a template file of `manifest`'s package and tries it out, so a
	/// template that cannot make a Duty never reaches a person.
	pub fn read(manifest: &AppManifest, id: &str, version: &str, text: &str) -> Result<Self> {
		let named = |error: String| Error::Invalid(format!("duty template '{id}': {error}"));
		let template: Self =
			serde_json::from_str(text).map_err(|error| named(error.to_string()))?;
		if template.id != id || template.version != version {
			return Err(named(format!(
				"its file says {}@{}, not the {id}@{version} of app.json",
				template.id, template.version
			)));
		}
		let mut blanks = Blanks::from([(NODE.into(), SAMPLE_NODE.into())]);
		for (name, parameter) in &template.parameters {
			parameter
				.check(name)
				.map_err(|error| named(error.to_string()))?;
			blanks.insert(name.clone(), parameter.sample());
		}
		template
			.fill(manifest, SAMPLE_NODE, blanks)
			.map_err(|error| named(error.to_string()))?;
		Ok(template)
	}

	/// Fills in the blanks for a Duty in `node`. A parameter the template does
	/// not have is refused.
	pub fn render(
		&self,
		manifest: &AppManifest,
		node: &NodeName,
		mut given: BTreeMap<String, String>,
	) -> Result<DutyDraft> {
		let mut blanks = Blanks::from([(NODE.into(), node.as_str().into())]);
		for (name, parameter) in &self.parameters {
			blanks.insert(name.clone(), parameter.read(name, &mut given)?);
		}
		if let Some(unknown) = given.keys().next() {
			return Err(Error::Invalid(format!(
				"the template has no parameter {unknown:?}"
			)));
		}
		let mut draft = self.fill(manifest, node.as_str(), blanks)?;
		for trigger in &mut draft.triggers {
			trigger.normalize();
			trigger.validate()?;
		}
		Ok(draft)
	}

	fn fill(&self, manifest: &AppManifest, node: &str, mut blanks: Blanks) -> Result<DutyDraft> {
		let definition: Definition =
			serde_json::from_value(substitute(manifest, &blanks, &self.duty)?)
				.map_err(|error| Error::Invalid(format!("its duty: {error}")))?;
		if definition.agent.is_some() || definition.playbook.is_some() || definition.conductor {
			return Err(Error::Invalid(
				"whoever creates the Duty chooses its Agent, so the template names none".into(),
			));
		}
		// They change what the Duty may do or whose work it reaches, so the
		// person sets them, never the app.
		if definition.approval_mode.is_some()
			|| definition.scratch_space_id.is_some()
			|| definition.goal.is_some()
			|| definition.task_model.is_some()
		{
			return Err(Error::Invalid(
				"a template cannot set approval_mode, scratch_space_id, goal or task_model".into(),
			));
		}
		let mut triggers = Vec::new();
		for trigger in &self.triggers {
			let items = match &trigger.for_each {
				None => vec![None],
				Some(list) => match blanks.get(list) {
					Some(Value::Array(items)) => items.iter().cloned().map(Some).collect(),
					_ => {
						return Err(Error::Invalid(format!(
							"for_each {list:?} is not a uuid_list parameter"
						)));
					}
				},
			};
			for item in items {
				match item {
					Some(item) => blanks.insert(ITEM.into(), item),
					None => blanks.remove(ITEM),
				};
				let trigger: CreateTrigger =
					serde_json::from_value(substitute(manifest, &blanks, &trigger.trigger)?)
						.map_err(|error| Error::Invalid(format!("its trigger: {error}")))?;
				// A webhook's secret is shown once to the person who makes it, and
				// a Watcher is part of the Duty.
				if matches!(
					trigger.kind,
					TriggerKind::Webhook
						| TriggerKind::Watcher
						| TriggerKind::ConductorResult
						| TriggerKind::ThreadResult
				) {
					return Err(Error::Invalid(
						"a template cannot set up a webhook or a watcher trigger".into(),
					));
				}
				triggers.push(trigger);
			}
		}
		Ok(DutyDraft {
			template_id: self.id.clone(),
			template_version: self.version.clone(),
			name: self.name.clone(),
			description: self.description.clone(),
			node: node.to_owned(),
			definition,
			triggers,
		})
	}
}

/// `value` with its blanks filled in.
fn substitute(manifest: &AppManifest, blanks: &Blanks, value: &Value) -> Result<Value> {
	Ok(match value {
		Value::String(text) => fill_text(manifest, blanks, text)?,
		Value::Array(items) => items
			.iter()
			.map(|item| substitute(manifest, blanks, item))
			.collect::<Result<_>>()?,
		Value::Object(fields) => {
			let mut filled = Map::new();
			for (key, field) in fields {
				let field = match (key.as_str(), field) {
					// A value put into code as text would run as code. Python reads
					// a JSON string or number as a literal; a shell does not.
					("source", Value::String(code)) if fields.contains_key("language") => {
						if fields["language"] == "python" {
							fill_code(manifest, blanks, code)?.into()
						} else {
							code.clone().into()
						}
					}
					_ => substitute(manifest, blanks, field)?,
				};
				filled.insert(key.clone(), field);
			}
			Value::Object(filled)
		}
		other => other.clone(),
	})
}

/// Splits `text` at its blanks and joins it with what `fill` makes of each.
fn replace(text: &str, mut fill: impl FnMut(&str) -> Result<String>) -> Result<String> {
	let mut out = String::with_capacity(text.len());
	let mut rest = text;
	while let Some(start) = rest.find("${") {
		out.push_str(&rest[..start]);
		let blank = &rest[start + 2..];
		let end = blank
			.find('}')
			.ok_or_else(|| Error::Invalid("a ${ has no closing brace".into()))?;
		out.push_str(&fill(&blank[..end])?);
		rest = &blank[end + 1..];
	}
	out.push_str(rest);
	Ok(out)
}

fn blank(manifest: &AppManifest, blanks: &Blanks, name: &str) -> Result<Value> {
	if let Some(tool) = name.strip_prefix("tool:") {
		return manifest
			.bundled_tools
			.iter()
			.find(|bundled| bundled.name == tool)
			.map(|bundled| {
				format!(
					"{}@{}",
					bundled.qualified_name(&manifest.id),
					manifest.version
				)
				.into()
			})
			.ok_or_else(|| Error::Invalid(format!("the app has no bundled tool {tool:?}")));
	}
	blanks
		.get(name)
		.cloned()
		.ok_or_else(|| Error::Invalid(format!("${{{name}}} names no parameter")))
}

fn fill_text(manifest: &AppManifest, blanks: &Blanks, text: &str) -> Result<Value> {
	if let Some(name) = text
		.strip_prefix("${")
		.and_then(|rest| rest.strip_suffix('}'))
		&& !name.contains(['{', '}'])
	{
		return blank(manifest, blanks, name);
	}
	replace(text, |name| {
		Ok(match blank(manifest, blanks, name)? {
			Value::String(text) => text,
			other => other.to_string(),
		})
	})
	.map(Value::String)
}

fn fill_code(manifest: &AppManifest, blanks: &Blanks, code: &str) -> Result<String> {
	replace(code, |name| {
		let name = name.strip_suffix(":json").ok_or_else(|| {
			Error::Invalid(format!(
				"code takes ${{{name}:json}}, a literal, not ${{{name}}}"
			))
		})?;
		Ok(blank(manifest, blanks, name)?.to_string())
	})
}
