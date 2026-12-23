//! A Conductor names work, never a Run, grant or execution state (ADR 0213).
pub mod nodes;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "TopologyMigrationMode")]
pub enum Mode {
	#[default]
	Automatic,
	ApprovalRequired,
	Fixed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "TopologyWorkPiece")]
pub struct PieceRef {
	pub id: String,
	pub holder: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "TopologyMigration")]
pub struct Plan {
	pub id: String,
	pub reason: String,
	pub evidence: String,
	#[serde(default)]
	pub mappings: Vec<Mapping>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "TopologyMigrationMapping")]
pub struct Mapping {
	#[serde(default)]
	pub sources: Vec<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub select_holder: Option<String>,
	pub destinations: Vec<Destination>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub units: Vec<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub overlap_reason: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub retire_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "TopologyMigrationDestination")]
pub struct Destination {
	pub holder: String,
	pub instruction: String,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub units: Vec<String>,
}

/// Only the host supplies these fields. A replay never runs a selector again.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
	pub plan: Plan,
	pub signature: String,
	pub reorganization: String,
	pub from_revision: u64,
	pub sources: Vec<PieceRef>,
}

fn required(value: &str, field: &str) -> Result<(), String> {
	if value.trim().is_empty() || value.contains('\0') {
		return Err(format!("Supply a nonempty {field}."));
	}
	Ok(())
}

impl Plan {
	/// The free texts. Work units name work, so they are not among them.
	pub(super) fn texts_mut(&mut self) -> impl Iterator<Item = &mut String> {
		[&mut self.reason, &mut self.evidence]
			.into_iter()
			.chain(self.mappings.iter_mut().flat_map(|mapping| {
				mapping
					.destinations
					.iter_mut()
					.map(|destination| &mut destination.instruction)
					.chain(mapping.overlap_reason.as_mut())
					.chain(mapping.retire_reason.as_mut())
			}))
	}

	/// Resolve on the checked snapshot. Applying this returned plan can only
	/// touch those IDs, even when another piece later reaches the same holder.
	pub fn resolve(mut self, available: &[PieceRef]) -> Result<Self, String> {
		required(&self.id, "migration id")?;
		if self.id.len() > 128 || self.id.trim() != self.id {
			return Err(
				"Use a migration id of at most 128 bytes without surrounding spaces.".into(),
			);
		}
		required(&self.reason, "reason for the migration")?;
		required(&self.evidence, "observation supporting the change")?;
		let known: BTreeSet<_> = available.iter().map(|piece| piece.id.as_str()).collect();
		let mut selected = BTreeSet::new();
		for mapping in &mut self.mappings {
			if let Some(holder) = mapping.select_holder.take() {
				if !mapping.sources.is_empty() {
					return Err("Specify either sources or select_holder.".into());
				}
				mapping.sources = available
					.iter()
					.filter(|p| p.holder == holder)
					.map(|p| p.id.clone())
					.collect();
			}
			if mapping.sources.is_empty() {
				return Err("Each mapping must select existing work.".into());
			}
			for id in &mapping.sources {
				if !known.contains(id.as_str()) {
					return Err(format!(
						"Work {id} is no longer available. Check the current assignments."
					));
				}
				if !selected.insert(id.clone()) {
					return Err(format!(
						"Work {id} appears more than once. Use one mapping for a split."
					));
				}
			}
			mapping.check_scope()?;
		}
		Ok(self)
	}

	pub fn requires_approval(&self, mode: Mode) -> bool {
		mode != Mode::Automatic || self.mappings.iter().any(|m| m.destinations.is_empty())
	}

	pub fn selected(&self, pieces: &[PieceRef]) -> Vec<PieceRef> {
		let selected: BTreeSet<_> = self.mappings.iter().flat_map(|m| &m.sources).collect();
		pieces
			.iter()
			.filter(|p| selected.contains(&p.id))
			.cloned()
			.collect()
	}
}

impl Mapping {
	fn check_scope(&self) -> Result<(), String> {
		if self.destinations.is_empty() {
			return required(
				self.retire_reason.as_deref().unwrap_or_default(),
				"reason for retiring work",
			);
		}
		if self.retire_reason.is_some() {
			return Err("A mapping cannot both retire and reassign work.".into());
		}
		let expected: BTreeSet<_> = self.units.iter().collect();
		if expected.len() != self.units.len() || expected.iter().any(|s| s.trim().is_empty()) {
			return Err("Source units must be unique and nonempty.".into());
		}
		let mut counts = BTreeMap::new();
		for target in &self.destinations {
			required(&target.holder, "destination Participant")?;
			required(&target.instruction, "handoff instruction")?;
			if expected.is_empty() != target.units.is_empty() {
				return Err(
					"For a structured split, list the source units and each destination's share."
						.into(),
				);
			}
			let mut local = BTreeSet::new();
			for unit in &target.units {
				if !expected.contains(unit) || !local.insert(unit) {
					return Err(format!("Unexpected or repeated destination unit {unit}."));
				}
				*counts.entry(unit).or_insert(0usize) += 1;
			}
		}
		let missing: Vec<_> = expected
			.iter()
			.filter(|u| !counts.contains_key(**u))
			.collect();
		let repeated: Vec<_> = counts
			.iter()
			.filter(|(_, n)| **n > 1)
			.map(|(u, _)| u)
			.collect();
		if !missing.is_empty()
			|| (!repeated.is_empty()
				&& self
					.overlap_reason
					.as_deref()
					.is_none_or(|s| s.trim().is_empty()))
		{
			return Err(format!(
				"Uncovered units {missing:?}. Overlapping units {repeated:?} require an explanation."
			));
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	fn piece(id: &str) -> PieceRef {
		PieceRef {
			id: id.into(),
			holder: "author".into(),
		}
	}

	fn plan() -> Plan {
		serde_json::from_value(json!({
			"id":"chapters","reason":"parallel review","evidence":"six drafts waiting",
			"mappings":[{"select_holder":"author","units":["1","2","3"],
				"destinations":[{"holder":"b","instruction":"review first","units":["1","2"]},
					{"holder":"c","instruction":"review rest","units":["3"]}]}]
		}))
		.unwrap()
	}

	#[test]
	fn checked_selection_survives_arrivals_but_rejects_a_missing_source() {
		let checked = plan().resolve(&[piece("draft")]).unwrap();
		assert_eq!(
			checked
				.clone()
				.resolve(&[piece("draft"), piece("late")])
				.unwrap(),
			checked
		);
		assert!(checked.resolve(&[piece("late")]).is_err());
	}

	#[test]
	fn coverage_reports_both_gaps_and_overlap_and_requires_an_explanation() {
		let mut p = plan();
		p.mappings[0].destinations[1].units = vec!["2".into()];
		let error = p.clone().resolve(&[piece("draft")]).unwrap_err();
		assert!(error.contains('3') && error.contains('2'), "{error}");
		p.mappings[0].destinations[1].units.push("3".into());
		assert!(p.clone().resolve(&[piece("draft")]).is_err());
		p.mappings[0].overlap_reason = Some("independent readings of chapter two".into());
		assert!(p.resolve(&[piece("draft")]).is_ok());
	}

	#[test]
	fn retirement_requires_a_reason_and_approval_even_in_automatic_mode() {
		let mut p = plan();
		assert!(!p.requires_approval(Mode::Automatic));
		assert!(p.requires_approval(Mode::Fixed) && p.requires_approval(Mode::ApprovalRequired));
		p.mappings[0].destinations.clear();
		assert!(p.clone().resolve(&[piece("draft")]).is_err());
		p.mappings[0].retire_reason = Some("withdrawn by requester".into());
		assert!(
			p.resolve(&[piece("draft")])
				.unwrap()
				.requires_approval(Mode::Automatic)
		);
	}
}
