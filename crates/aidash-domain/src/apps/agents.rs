//! The Agents an app asks (#1658 d46). An app names each one or leaves the name
//! empty for whoever approves the version to fill in.
use super::manifest::AppManifest;
use crate::{
	Error, Result,
	app_api::{DeclaredEffect, DeclaredEffects},
	registry::EntityRef,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// One place in an app that asks an Agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppAgent {
	/// Names the place. A later version that keeps it keeps the approver's choice.
	pub id: String,
	/// What the approver reads, such as "Checks an invoice".
	pub purpose: String,
	/// `<id>` or `<id>@<version>`. Omitted, the approver chooses.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub agent: Option<String>,
}

/// The Agents an approver chose, by the place that asks them. Each is written as
/// [`AppAgent::agent`] is.
pub type ChosenAgents = BTreeMap<String, String>;

fn names_an_agent(agent: &str) -> bool {
	EntityRef::parse_short(agent).is_some()
		&& DeclaredEffect::parse(&format!("agent:{agent}")).is_ok()
}

/// Places whose Agent the app leaves to its approver.
fn open(places: &[AppAgent]) -> impl Iterator<Item = &AppAgent> {
	places.iter().filter(|place| place.agent.is_none())
}

impl AppManifest {
	/// The Agent `place` asks: the one the app names, or the approver's choice.
	pub fn agent_at(&self, place: &str, chosen: &ChosenAgents) -> Option<String> {
		let place = self.agents.iter().find(|known| known.id == place)?;
		place
			.agent
			.clone()
			.or_else(|| chosen.get(&place.id).cloned())
	}

	/// What the version may do once approved with `chosen`. An open place without
	/// a choice adds nothing, so its Agent call is refused.
	pub fn approved_effects(&self, chosen: &ChosenAgents) -> Result<DeclaredEffects> {
		let agents = open(&self.agents)
			.filter_map(|place| chosen.get(&place.id))
			.map(|agent| DeclaredEffect::parse(&format!("agent:{agent}")))
			.collect::<Result<Vec<_>>>()?;
		Ok(self
			.effective_declared_effects()?
			.union(&DeclaredEffects::new(agents)))
	}
}

/// Settles the open places of a version under approval. `kept` holds the choices
/// already made for this version or an earlier one. They count as filled in, so
/// the approver neither has to nor may choose again there, even when the Agent
/// can no longer be used (#1658 d46).
pub fn choose_agents(
	places: &[AppAgent],
	kept: &ChosenAgents,
	given: &ChosenAgents,
) -> Result<ChosenAgents> {
	let mut settled = ChosenAgents::new();
	let mut missing = Vec::new();
	for place in open(places) {
		match (kept.get(&place.id), given.get(&place.id)) {
			(Some(kept), None) => settled.insert(place.id.clone(), kept.clone()),
			(Some(kept), Some(given)) if kept == given => {
				settled.insert(place.id.clone(), kept.clone())
			}
			(None, Some(given)) if !names_an_agent(given) => {
				return Err(Error::Invalid(format!(
					"the Agent of '{}' must be '<id>' or '<id>@<version>'",
					place.id
				)));
			}
			(None, Some(given)) => settled.insert(place.id.clone(), given.clone()),
			(Some(_), Some(_)) => {
				return Err(Error::Invalid(format!(
					"the Agent of '{}' was chosen for an earlier version and is kept",
					place.id
				)));
			}
			(None, None) => {
				missing.push(place.id.as_str());
				None
			}
		};
	}
	if let Some(unknown) = given.keys().find(|id| !settled.contains_key(*id)) {
		if !missing.contains(&unknown.as_str()) {
			return Err(Error::Invalid(format!(
				"the app leaves no Agent to choose at '{unknown}'"
			)));
		}
	}
	if !missing.is_empty() {
		return Err(Error::Invalid(format!(
			"choose an Agent for: {}",
			missing.join(", ")
		)));
	}
	Ok(settled)
}

/// Problems of the places a manifest lists.
pub(super) fn problems(manifest: &AppManifest, valid_id: impl Fn(&str) -> bool) -> Vec<String> {
	let mut problems = Vec::new();
	let mut seen = BTreeSet::new();
	let needs_no_approval = manifest.source == super::AppSource::Builtin;
	for place in &manifest.agents {
		if !valid_id(&place.id) {
			problems.push(format!("invalid Agent place id '{}'", place.id));
		}
		if !seen.insert(place.id.as_str()) {
			problems.push(format!("duplicate Agent place id '{}'", place.id));
		}
		if place.purpose.trim().is_empty() || place.purpose.chars().any(char::is_control) {
			problems.push(format!("Agent place '{}' must say its purpose", place.id));
		}
		match &place.agent {
			Some(agent) if !names_an_agent(agent) => {
				problems.push(format!(
					"Agent place '{}' must name '<id>' or '<id>@<version>'",
					place.id
				));
			}
			// Nobody approves a built-in app, so nobody could fill it in.
			None if needs_no_approval => {
				problems.push(format!(
					"a built-in app must name the Agent of '{}'",
					place.id
				));
			}
			_ => {}
		}
	}
	problems
}
