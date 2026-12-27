//! Unified Declared Effects shared by Tenant Apps and Script tools (#1866 d6, d17).
use crate::{Error, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeSet;
use std::fmt;

/// Read-only Aidash data kinds exposed through the App API (#1866 d2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AidashDataKind {
	Tasks,
	Runs,
	Drive,
	People,
	Duties,
	Decisions,
	Spend,
	Settings,
}

impl AidashDataKind {
	pub const ALL: [Self; 8] = [
		Self::Tasks,
		Self::Runs,
		Self::Drive,
		Self::People,
		Self::Duties,
		Self::Decisions,
		Self::Spend,
		Self::Settings,
	];

	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Tasks => "tasks",
			Self::Runs => "runs",
			Self::Drive => "drive",
			Self::People => "people",
			Self::Duties => "duties",
			Self::Decisions => "decisions",
			Self::Spend => "spend",
			Self::Settings => "settings",
		}
	}

	pub fn parse(raw: &str) -> Result<Self> {
		match raw {
			"tasks" => Ok(Self::Tasks),
			"runs" => Ok(Self::Runs),
			"drive" => Ok(Self::Drive),
			"people" => Ok(Self::People),
			"duties" => Ok(Self::Duties),
			"decisions" => Ok(Self::Decisions),
			"spend" => Ok(Self::Spend),
			"settings" => Ok(Self::Settings),
			other => Err(Error::Invalid(format!(
				"unknown Aidash data kind '{other}'"
			))),
		}
	}
}

impl fmt::Display for AidashDataKind {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.as_str())
	}
}

fn validate_effect_target(kind: &str, name: &str) -> Result<String> {
	if name.is_empty()
		|| name.len() > 256
		|| name.chars().any(|c| c.is_control() || c.is_whitespace())
	{
		return Err(Error::Invalid(format!(
			"invalid {kind} effect target '{name}'"
		)));
	}
	Ok(name.to_owned())
}

/// One declared effect entry in an app version or Script tool version (#1866 d6, d17).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DeclaredEffect {
	RecordsRead,
	RecordsWrite,
	Aidash(AidashDataKind),
	Notify,
	/// Send an event, now or later, and cancel one that waits (#1658 d45).
	EventsEmit,
	ExternalService(String),
	Model(String),
	Agent(String),
}

impl DeclaredEffect {
	pub fn parse(raw: &str) -> Result<Self> {
		if raw.is_empty() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
			return Err(Error::Invalid(format!("invalid declared effect '{raw}'")));
		}
		match raw {
			"records:read" => return Ok(Self::RecordsRead),
			"records:write" => return Ok(Self::RecordsWrite),
			"notify" => return Ok(Self::Notify),
			"events:emit" => return Ok(Self::EventsEmit),
			_ => {}
		}
		if let Some(kind) = raw.strip_prefix("aidash:") {
			return Ok(Self::Aidash(AidashDataKind::parse(kind)?));
		}
		if let Some(service) = raw.strip_prefix("external:") {
			return Ok(Self::ExternalService(validate_effect_target(
				"external", service,
			)?));
		}
		if let Some(model) = raw.strip_prefix("model:") {
			return Ok(Self::Model(validate_effect_target("model", model)?));
		}
		if let Some(agent) = raw.strip_prefix("agent:") {
			return Ok(Self::Agent(validate_effect_target("agent", agent)?));
		}
		Err(Error::Invalid(format!("unknown declared effect '{raw}'")))
	}
}

impl fmt::Display for DeclaredEffect {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::RecordsRead => f.write_str("records:read"),
			Self::RecordsWrite => f.write_str("records:write"),
			Self::Aidash(kind) => write!(f, "aidash:{}", kind.as_str()),
			Self::Notify => f.write_str("notify"),
			Self::EventsEmit => f.write_str("events:emit"),
			Self::ExternalService(service) => write!(f, "external:{service}"),
			Self::Model(model) => write!(f, "model:{model}"),
			Self::Agent(agent) => write!(f, "agent:{agent}"),
		}
	}
}

impl Serialize for DeclaredEffect {
	fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
		serializer.serialize_str(&self.to_string())
	}
}

impl<'de> Deserialize<'de> for DeclaredEffect {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
		let raw = String::deserialize(deserializer)?;
		Self::parse(&raw).map_err(serde::de::Error::custom)
	}
}

/// Set of Declared Effects authorized for an app version or Script tool version.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DeclaredEffects(pub BTreeSet<DeclaredEffect>);

/// A reference as it was asked for, and its ID alone.
fn names(reference: &str) -> impl Iterator<Item = String> + '_ {
	let id = reference.split_once('@').map(|(id, _)| id);
	std::iter::once(reference).chain(id).map(str::to_owned)
}

impl DeclaredEffects {
	pub fn new(effects: impl IntoIterator<Item = DeclaredEffect>) -> Self {
		Self(effects.into_iter().collect())
	}

	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}

	pub fn iter(&self) -> impl Iterator<Item = &DeclaredEffect> {
		self.0.iter()
	}

	pub fn contains(&self, effect: &DeclaredEffect) -> bool {
		self.0.contains(effect)
	}

	pub fn allows_records_read(&self) -> bool {
		self.0.contains(&DeclaredEffect::RecordsRead)
	}

	pub fn allows_records_write(&self) -> bool {
		self.0.contains(&DeclaredEffect::RecordsWrite)
	}

	pub fn allows_aidash(&self, kind: AidashDataKind) -> bool {
		self.0.contains(&DeclaredEffect::Aidash(kind))
	}

	pub fn allows_notify(&self) -> bool {
		self.0.contains(&DeclaredEffect::Notify)
	}

	pub fn allows_events_emit(&self) -> bool {
		self.0.contains(&DeclaredEffect::EventsEmit)
	}

	pub fn allows_external(&self, service: &str) -> bool {
		self.0
			.contains(&DeclaredEffect::ExternalService(service.to_owned()))
	}

	/// `model:<id>` allows every version of the model, `model:<id>@<version>`
	/// that version only.
	pub fn allows_model(&self, model: &str) -> bool {
		names(model).any(|name| self.0.contains(&DeclaredEffect::Model(name)))
	}

	/// `agent:<id>` allows every version of the Agent, `agent:<id>@<version>`
	/// that version only.
	pub fn allows_agent(&self, agent: &str) -> bool {
		names(agent).any(|name| self.0.contains(&DeclaredEffect::Agent(name)))
	}

	pub fn union(&self, other: &Self) -> Self {
		Self(self.0.union(&other.0).cloned().collect())
	}
}
