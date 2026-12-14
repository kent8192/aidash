//! Per-Task Topology Migration validation and piece projection for the Task Plan (ADR 0213).
use super::super::Saved;
use super::read_team;
use crate::{Error, Result};
use aidash_domain::topology::{
	self, Topology,
	migration::{PieceRef, Plan},
};
use reinhardt::db::backends::TransactionExecutor;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Project active Subnode `work_pieces` keyed by visible Task ID without
/// exposing private payloads or unreadable Cards.
pub(super) async fn work_pieces(
	tx: &mut dyn TransactionExecutor,
	fields: &BTreeMap<String, Value>,
) -> Result<BTreeMap<String, Vec<PieceRef>>> {
	let mut by_task = BTreeMap::new();
	let Some(cards) = fields.get("cards").and_then(Value::as_object) else {
		return Ok(by_task);
	};
	let entries = fields
		.get("plan")
		.and_then(|plan| plan.get("entries"))
		.and_then(Value::as_object);
	for (id, value) in cards {
		let retired = entries
			.and_then(|map| map.get(id))
			.and_then(|entry| entry.get("retired"))
			.is_some_and(|flag| !flag.is_null());
		if retired {
			continue;
		}
		let subnode: Uuid = serde_json::from_value(value.clone())?;
		let team = read_team(tx, subnode).await?;
		by_task.insert(id.clone(), team.runtime.work.pieces());
	}
	Ok(by_task)
}

/// Validate a Task's migration plan against its old Subnode state and
/// destination Topology before any Task Plan or Subnode mutation occurs.
pub(super) fn check_task(
	id: &str,
	previous: Option<&Saved>,
	destination: &Topology,
	plan: &Plan,
) -> Result<()> {
	let saved = previous
		.ok_or_else(|| Error::Refused(format!("Task {id} has no running team to migrate.")))?;
	if saved.state.stopped.is_some() {
		return Err(Error::Refused(format!(
			"Task {id} is stopping or stopped and cannot migrate work."
		)));
	}
	if serde_json::to_vec(plan)?.len() > topology::MAX_DOCUMENT_BYTES {
		return Err(Error::Refused("The migration exceeds 256 KiB.".into()));
	}
	if saved.state.migrations.contains_key(&plan.id) {
		return Err(Error::Conflict(format!(
			"Migration {} was already applied to Task {id}.",
			plan.id
		)));
	}
	if plan
		.mappings
		.iter()
		.any(|mapping| mapping.select_holder.is_some())
	{
		return Err(Error::Refused(
			"Resolve select_holder with task_plan_read and submit the returned work IDs.".into(),
		));
	}
	let pieces = saved.runtime.work.pieces();
	let resolved = plan.clone().resolve(&pieces).map_err(Error::Refused)?;
	let reorganization =
		crate::registry::digest(&json!([destination, resolved.mappings, resolved.evidence]));
	if saved
		.state
		.migrations
		.values()
		.any(|record| record.reorganization == reorganization)
	{
		return Err(Error::Refused(
			"The same reorganization used the same evidence. Report what changed.".into(),
		));
	}
	let mut work = saved.runtime.work.clone();
	work.migrate(destination, &resolved)
		.map_err(Error::Refused)?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::topology::{
		ALL_PARTICIPANTS,
		migration::{Destination, Mapping, Record},
		parse,
	};

	fn topology(
		participants: &[&str],
		entries: &[&str],
		exits: &[&str],
		threads: Value,
	) -> Topology {
		let doc = json!({
			"participants": participants
				.iter()
				.map(|id| json!({"id": id, "agent": "writer@1", "why": "worker"}))
				.collect::<Vec<_>>(),
			"threads": threads,
			"entry_points": entries,
			"exit_points": exits,
			"why_entry_exit": "Route task work."
		});
		parse(&doc.to_string(), &ALL_PARTICIPANTS).unwrap()
	}

	fn saved_with_piece(doc: &Topology) -> (Saved, String) {
		let mut saved: Saved = serde_json::from_value(json!({
			"document": doc,
			"revision": 1,
			"subnode": null
		}))
		.unwrap();
		saved.runtime.work.handoff(doc, "Draft chapters").unwrap();
		saved.runtime.work.identify(1);
		let piece_id = saved.runtime.work.pieces()[0].id.clone();
		(saved, piece_id)
	}

	fn move_plan(id: &str, evidence: &str, piece_id: &str, holder: &str) -> Plan {
		Plan {
			id: id.into(),
			reason: "Move work to replacement".into(),
			evidence: evidence.into(),
			mappings: vec![Mapping {
				sources: vec![piece_id.into()],
				select_holder: None,
				destinations: vec![Destination {
					holder: holder.into(),
					instruction: "Continue draft".into(),
					units: vec![],
				}],
				units: vec![],
				overlap_reason: None,
				retire_reason: None,
			}],
		}
	}

	#[test]
	fn check_task_validates_old_plan_destination_and_prevents_duplicates() {
		let old_doc = topology(&["a"], &["a"], &["a"], json!([]));
		let new_doc = topology(&["b"], &["b"], &["b"], json!([]));
		let (mut saved, piece_id) = saved_with_piece(&old_doc);

		let valid = move_plan("mig-1", "a stalled on draft", &piece_id, "b");
		assert!(check_task("draft", Some(&saved), &new_doc, &valid).is_ok());

		// Missing previous team is refused.
		assert!(matches!(
			check_task("draft", None, &new_doc, &valid),
			Err(Error::Refused(_))
		));

		// Missing destination holder is refused without mutating state.
		let bad_dest = move_plan("mig-1", "a stalled on draft", &piece_id, "missing");
		assert!(matches!(
			check_task("draft", Some(&saved), &new_doc, &bad_dest),
			Err(Error::Refused(_))
		));

		// select_holder is refused until resolved to explicit piece IDs.
		let mut with_selector = valid.clone();
		with_selector.mappings[0].sources.clear();
		with_selector.mappings[0].select_holder = Some("a".into());
		assert!(matches!(
			check_task("draft", Some(&saved), &new_doc, &with_selector),
			Err(Error::Refused(_))
		));

		// Duplicate migration ID is rejected with Conflict; same reorganization with same evidence is refused.
		let resolved = valid.clone().resolve(&saved.runtime.work.pieces()).unwrap();
		let reorganization =
			crate::registry::digest(&json!([&new_doc, resolved.mappings, resolved.evidence]));
		saved.state.migrations.insert(
			valid.id.clone(),
			Record {
				plan: resolved,
				signature: "sig-1".into(),
				reorganization,
				from_revision: 1,
				sources: saved.runtime.work.pieces(),
			},
		);
		assert!(matches!(
			check_task("draft", Some(&saved), &new_doc, &valid),
			Err(Error::Conflict(_))
		));
		let repeated_reorg = move_plan("mig-2", "a stalled on draft", &piece_id, "b");
		assert!(matches!(
			check_task("draft", Some(&saved), &new_doc, &repeated_reorg),
			Err(Error::Refused(_))
		));
		let fresh_evidence = move_plan("mig-2", "new failure observed", &piece_id, "b");
		assert!(check_task("draft", Some(&saved), &new_doc, &fresh_evidence).is_ok());

		// Stopped team refuses migration.
		saved.state.stopped = Some("stopped".into());
		assert!(matches!(
			check_task("draft", Some(&saved), &new_doc, &fresh_evidence),
			Err(Error::Refused(_))
		));
	}
}
