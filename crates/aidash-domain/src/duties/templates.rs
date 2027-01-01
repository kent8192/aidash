//! A Marketplace Duty template suggests work and timing. Installation
//! supplies local bindings and creates a draft for the Requester to review.
use super::{Definition, Trigger, validate_title};
use crate::ids::{ConnectionId, WorkspaceId};
use crate::registry::{Entry, Package};
use crate::task::GoalText;
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The Marketplace package kind of a Duty template.
pub const KIND: &str = "duty_template";
/// The longest instruction for one trigger, in characters.
pub const INSTRUCTION_MAX: usize = 2_000;
/// The longest description a publisher writes for the Marketplace list.
pub const DESCRIPTION_MAX: usize = 1_000;

const DESCRIPTION_FROM_GOAL: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "DutyTemplate")]
pub struct Template {
	pub title: String,
	pub goal: GoalText,
	pub trigger: Trigger,
	/// Guides the installing person through local Script and Connection setup.
	pub instruction: String,
}

#[derive(Debug, Clone, Default)]
pub struct Bindings {
	pub roster: Vec<super::Assignment>,
	pub connection_id: Option<ConnectionId>,
	pub poll_script_tool_id: Option<Uuid>,
	pub filter_script_tool_id: Option<Uuid>,
}

/// How a template is listed in the Marketplace.
#[derive(Debug, Clone, Copy)]
pub struct Listing<'a> {
	pub package_id: &'a str,
	/// A semantic version such as `1.0.0`.
	pub version: &'a str,
	pub author: &'a str,
	/// A short description; the start of the Goal when empty.
	pub description: &'a str,
}

/// Prefixes of credentials that never belong in a template: Aidash's own
/// credentials and the services a Duty most often watches.
const CREDENTIAL_PREFIXES: &[&str] = &[
	"aidash_subject_",
	crate::identity::desktop::ACCESS_PREFIX,
	"ghp_",
	"gho_",
	"ghu_",
	"ghs_",
	"ghr_",
	"github_pat_",
	"glpat-",
	"xoxb-",
	"xoxp-",
	"xoxa-",
	"xapp-",
	"sk-ant-",
	"sk-or-",
	"sk-proj-",
	"AKIA",
	"ASIA",
	"AIza",
];
/// The fewest token characters after a prefix that make a credential, so
/// prose such as "ghp_ tokens" or "AKIA keys" passes.
const CREDENTIAL_MIN_TAIL: usize = 16;

fn token_char(c: char) -> bool {
	c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Whether `text` carries something that looks like a credential: a private
/// key block, or a known credential prefix at the start of a token followed
/// by at least 16 token characters. A best-effort guard against a publisher
/// shipping a token they wrote into a script, not a proof of absence.
pub fn secret_like(text: &str) -> bool {
	if text.contains("-----BEGIN") && text.contains("PRIVATE KEY") {
		return true;
	}
	CREDENTIAL_PREFIXES.iter().any(|prefix| {
		text.match_indices(prefix).any(|(index, _)| {
			let starts_token = text[..index]
				.chars()
				.next_back()
				.is_none_or(|c| !token_char(c));
			let tail = text[index + prefix.len()..]
				.chars()
				.take_while(|c| token_char(*c))
				.count();
			starts_token && tail >= CREDENTIAL_MIN_TAIL
		})
	})
}

fn refuse_secret(part: &str, text: &str) -> Result<()> {
	if secret_like(text) {
		return Err(Error::Invalid(format!(
			"a Duty template carries no secrets, and its {part} looks like it holds a credential; use a Workspace Connection"
		)));
	}
	Ok(())
}

fn instruction_valid(text: &str) -> bool {
	!text.trim().is_empty()
		&& text.chars().count() <= INSTRUCTION_MAX
		&& !text
			.chars()
			.any(|c| c.is_control() && c != '\n' && c != '\t')
}

impl Template {
	/// No Requester, credentials, private input or local ids travel.
	pub fn from_duty(definition: &Definition, instruction: String) -> Result<Self> {
		let template = Self {
			title: definition.title.clone(),
			goal: definition.goal.clone(),
			trigger: definition.trigger.clone(),
			instruction,
		};
		template.validate()?;
		Ok(template)
	}

	pub fn validate(&self) -> Result<()> {
		validate_title(&self.title)?;
		if !instruction_valid(&self.instruction) {
			return Err(Error::Invalid(
				"a Duty template needs trigger instructions".into(),
			));
		}
		self.trigger.validate(DateTime::UNIX_EPOCH)?;
		refuse_secret("title", &self.title)?;
		refuse_secret("Goal", self.goal.as_str())?;
		refuse_secret("trigger instruction", &self.instruction)?;
		refuse_secret("trigger", &serde_json::to_string(&self.trigger)?)
	}

	pub fn definition(&self, bindings: Bindings, now: DateTime<Utc>) -> Result<Definition> {
		self.validate()?;
		let definition = Definition {
			title: self.title.clone(),
			goal: self.goal.clone(),
			input: Default::default(),
			trigger: self.trigger.clone(),
			connection_id: bindings.connection_id,
			poll_script_tool_id: bindings.poll_script_tool_id,
			filter_script_tool_id: bindings.filter_script_tool_id,
			coalesce_by_key: false,
			initial_participants: super::starting_count(&bindings.roster)?,
			roster: bindings.roster,
		};
		definition.validate(now)?;
		Ok(definition)
	}

	/// The Marketplace package that carries the template. It names no
	/// permissions, dependencies or Tenant secrets.
	pub fn package(&self, listing: Listing<'_>) -> Result<Package> {
		self.validate()?;
		crate::marketplace::publication::validate_metadata(
			listing.package_id,
			listing.author,
			0,
			0,
		)?;
		semver::Version::parse(listing.version).map_err(|_| {
			Error::Invalid("a template's version is a semantic version such as 1.0.0".into())
		})?;
		let description = listing.description.trim();
		if description.chars().count() > DESCRIPTION_MAX
			|| description
				.chars()
				.any(|c| c.is_control() && c != '\n' && c != '\t')
		{
			return Err(Error::Invalid(format!(
				"a template's description may have at most {DESCRIPTION_MAX} characters without control characters"
			)));
		}
		refuse_secret("description", description)?;
		let description = if description.is_empty() {
			let first = self.goal.as_str().trim().lines().next().unwrap_or_default();
			first.chars().take(DESCRIPTION_FROM_GOAL).collect()
		} else {
			description.to_owned()
		};
		Ok(Package {
			entity: Entry {
				binding_normalization: None,
				installation: None,
				id: listing.package_id.to_owned(),
				version: listing.version.to_owned(),
				kind: KIND.to_owned(),
				name: [("en".to_owned(), self.title.trim().to_owned())].into(),
				description: [("en".to_owned(), description)].into(),
				capabilities: vec![],
				tags: vec![],
				languages: vec![],
				schema: serde_json::json!({}),
				config: serde_json::to_value(self)?,
			},
			author: listing.author.to_owned(),
			permissions: vec![],
			dependencies: vec![],
			secrets: vec![],
		})
	}

	/// The template a package carries. A package of another kind, one that
	/// names permissions, dependencies or Tenant secrets, and a template with
	/// a field it does not know (such as a secret) are refused.
	pub fn from_package(package: &Package) -> Result<Self> {
		if package.entity.kind != KIND {
			return Err(Error::Invalid("the package is not a Duty template".into()));
		}
		if !package.secrets.is_empty()
			|| !package.dependencies.is_empty()
			|| !package.permissions.is_empty()
		{
			return Err(Error::Invalid(
				"a Duty template names no Tenant secrets, dependencies or permissions".into(),
			));
		}
		let template: Self = serde_json::from_value(package.entity.config.clone())
			.map_err(|error| Error::Invalid(format!("not a valid Duty template: {error}")))?;
		template.validate()?;
		Ok(template)
	}
}

/// The template version a Duty was installed from, so a later version can be
/// offered to its Requester as an update. Updates are never applied by
/// themselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "DutyTemplateSource")]
pub struct Source {
	/// The Marketplace version's key.
	pub key: String,
	/// The Workspace that published it.
	pub workspace_id: WorkspaceId,
	pub package_id: String,
	pub version: String,
	/// The install request that created the Duty, so a retried install
	/// returns the Duty rather than creating another. Never shown.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(skip)]
	pub install_key: Option<Uuid>,
}

impl Source {
	pub fn of(version: &crate::marketplace::Version, install_key: Option<Uuid>) -> Self {
		Self {
			key: version.key.clone(),
			workspace_id: version.workspace_id,
			package_id: version.package_id.clone(),
			version: version.version.clone(),
			install_key,
		}
	}

	/// The source as people see it, without its install key.
	pub fn shown(&self) -> Self {
		Self {
			install_key: None,
			..self.clone()
		}
	}

	/// Whether `candidate` is a later version of the same template: the same
	/// package of the same publisher in the same Workspace, with a greater
	/// semantic version.
	pub fn superseded_by(&self, candidate: &crate::marketplace::Version) -> bool {
		candidate.kind == KIND && self.precedes(&Self::of(candidate, None))
	}

	/// Whether `later` is a later version of the same template.
	pub fn precedes(&self, later: &Self) -> bool {
		if later.workspace_id != self.workspace_id || later.package_id != self.package_id {
			return false;
		}
		match (
			semver::Version::parse(&self.version),
			semver::Version::parse(&later.version),
		) {
			(Ok(current), Ok(next)) => next > current,
			_ => false,
		}
	}
}

#[cfg(test)]
mod tests;
