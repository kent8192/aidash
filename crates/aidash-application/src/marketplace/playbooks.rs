//! Playbooks in the Marketplace (#1499; contract section 6): the seat
//! recommendations that become dependencies, the six checks a publication runs
//! before a package exists, the digest a publisher confirms, and the Recall
//! that refuses a version at Thread start, at Duty Task start and in search.
//!
//! A Playbook is a Registry definition of kind
//! [`aidash_domain::playbook::KIND`] whose `config` is the Playbook document.
//! The document rules themselves live in `aidash_domain::playbook`; this module
//! holds what publishing one adds: which Agents a package depends on, and the
//! confirmation and Recall around it.
use super::definitions;
use crate::{
	Error, Result,
	ports::marketplace::{DefinitionScope, PlaybookRecallScope},
	registry::system,
};

/// The Recall a Playbook version carries, and the Duties it tells, are the
/// port's own data; this module is where lane B calls them.
pub use crate::ports::marketplace::{PlaybookRecall, PublishedPlaybook, RecalledDuty};
use aidash_domain::{
	marketplace::Dependency,
	playbook::{KIND, Playbook, SeatKind},
	registry::{EntityRef, Entry, rules::digest},
	topology::Violation,
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::BTreeSet;

/// A Recall gives a reason of 1 to 500 characters, as a departure does.
pub const MAX_REASON_CHARS: usize = 500;

/// Whether a publication must already be confirmed by the digest of the
/// document the person was shown. A preview is how the person gets that digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirmation {
	/// A publication, which the request confirms.
	Required,
	/// A publication preview, which names the digest to confirm.
	Preview,
}

/// One Agent a seat recommends, before its version is resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeatAgent {
	/// `/tasks/<task id>/topology/participants/<seat id>`.
	pub path: String,
	pub id: String,
	/// The version the author wrote, or `None` when the seat names none.
	pub version: Option<String>,
}

/// The digest of the Playbook document `config` holds. A publication request
/// echoes the digest of the document the person was shown, and the same bytes
/// are hashed here.
pub fn document_digest(config: &Value) -> String {
	digest(config)
}

/// The Playbook this entry holds, decoded. `shown` is the digest of the
/// document the person was shown, when there is one; a document that changed
/// since it was read is refused before any of its rules run.
///
/// The document rules (decision 20's checks 1, 2, 3 and 5) are
/// [`Playbook::violations`], which [`prepare`] reports together with the
/// publication's own checks 4 and 6.
pub fn document(entry: &Entry, shown: Option<&str>) -> Result<Playbook> {
	let playbook = Playbook::decode(&entry.config.to_string()).map_err(refusal)?;
	if let Some(shown) = shown
		&& shown != document_digest(&entry.config)
	{
		return Err(Error::Invalid(
			"the Playbook changed since it was shown: read it again and publish the document you saw"
				.into(),
		));
	}
	Ok(playbook)
}

/// Whether `id` names one of the Built-in Agents the Deployment offers.
///
/// The seat carries a reference whose version may be absent or may differ from
/// the Built-in version, and a Built-in Agent needs no dependency at any
/// version, so the ID alone decides it here. The server's list is
/// `registry::system::agents`, which is authoritative (contract section 7).
pub fn is_built_in_agent(id: &str) -> bool {
	system::agents::IDS.contains(&id)
}

/// Split a recommendation written as `id` or `id@version`.
pub fn split(reference: &str) -> (&str, Option<&str>) {
	aidash_domain::marketplace::definitions::reference_parts(reference)
}

/// Every `agent` seat of the document, in document order, Built-in Agents
/// included. An External Agent, a person and a Node seat is never a
/// dependency, so it is not listed.
pub fn seat_agents(playbook: &Playbook) -> Vec<SeatAgent> {
	let mut agents = Vec::new();
	for task in &playbook.tasks {
		for seat in task.seats() {
			if seat.kind != SeatKind::Agent {
				continue;
			}
			let Some(reference) = &seat.r#ref else {
				continue;
			};
			let (id, version) = split(reference);
			if id.is_empty() {
				continue;
			}
			agents.push(SeatAgent {
				path: format!("/tasks/{}/topology/participants/{}", task.id, seat.id),
				id: id.to_owned(),
				version: version.map(str::to_owned),
			});
		}
	}
	agents
}

/// Only unversioned recommendations need an ID-only match.
/// An installed Playbook still stands for the exact dependency its package
/// records when the seat names none.
pub(super) fn unversioned_agent_ids(config: &Value) -> BTreeSet<String> {
	config
		.get("tasks")
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.filter_map(|task| {
			task.pointer("/topology/participants")
				.and_then(Value::as_array)
		})
		.flatten()
		.filter(|seat| seat.get("kind").and_then(Value::as_str) == Some("agent"))
		.filter_map(|seat| seat.get("ref").and_then(Value::as_str))
		.filter_map(|recommended| {
			let (id, version) = split(recommended);
			version.is_none().then(|| id.to_owned())
		})
		.collect()
}

/// The exact Agent versions a Playbook's publication depends on. A seat
/// without a version resolves to the newest version in the publisher's
/// Registry. Refuse unresolved seats before walking the dependency graph.
async fn freeze_seats(
	scope: &mut dyn DefinitionScope,
	entry: &Entry,
) -> Result<(Entry, Vec<EntityRef>)> {
	let mut frozen = entry.clone();
	let mut missing = Vec::new();
	let mut seen = BTreeSet::new();
	let mut references = Vec::new();
	for task in frozen.config["tasks"]
		.as_array_mut()
		.ok_or_else(|| Error::Internal("frozen playbook holds no tasks".into()))?
	{
		let task_id = task["id"]
			.as_str()
			.ok_or_else(|| Error::Internal("frozen playbook task holds no id".into()))?
			.to_owned();
		for seat in task["topology"]["participants"]
			.as_array_mut()
			.ok_or_else(|| Error::Internal("frozen playbook task holds no participants".into()))?
		{
			if seat["kind"] != "agent" {
				continue;
			}
			let Some(recommendation) = seat["ref"].as_str() else {
				continue;
			};
			let (id, version) = split(recommendation);
			if is_built_in_agent(id) {
				continue;
			}
			let version = match version {
				Some(version) => Some(version.to_owned()),
				None => scope.newest_version(id, "agent").await?,
			};
			let reference = EntityRef {
				id: id.into(),
				version: version.unwrap_or_default(),
			};
			let available = if reference.version.is_empty() {
				false
			} else {
				match scope.catalog(&reference, "registry.read").await {
					Ok(agent) => {
						agent.kind == "agent"
							&& agent.id == reference.id
							&& agent.version == reference.version
					}
					Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => false,
					Err(error) => return Err(error),
				}
			};
			if !available {
				let seat_id = seat["id"]
					.as_str()
					.ok_or_else(|| Error::Internal("frozen playbook seat holds no id".into()))?;
				missing.push(Violation::new(
					aidash_domain::topology::Rule::NamedEntities,
					"missing_agent_dependency",
					format!("/tasks/{task_id}/topology/participants/{seat_id}/ref"),
					"Recommend an available listed Agent.",
				));
				continue;
			}
			seat["ref"] = Value::String(format!("{}@{}", reference.id, reference.version));
			if seen.insert((reference.id.clone(), reference.version.clone())) {
				references.push(reference);
			}
		}
	}
	if !missing.is_empty() {
		return Err(refusal(missing));
	}
	Ok((frozen, references))
}

pub(super) fn confirm(
	entry: &Entry,
	shown: Option<&str>,
	confirmation: Confirmation,
) -> Result<Playbook> {
	if confirmation == Confirmation::Required && shown.is_none() {
		return Err(Error::Invalid(
			"publishing a Playbook needs the digest of the document that was shown".into(),
		));
	}
	document(entry, shown)
}

/// Check a Playbook publication and resolve the package's dependencies.
///
/// A seat's Agent that is itself a Listing becomes a dependency, recorded at
/// the exact version the publisher's Registry holds (decision 19); one that is
/// not a Listing leaves its seat refused by check 6. The returned graph is the
/// package's dependency list, transitive closure included.
pub(crate) async fn prepare(
	scope: &mut dyn DefinitionScope,
	entry: &Entry,
	shown: Option<&str>,
	confirmation: Confirmation,
	node: &str,
) -> Result<(Entry, Vec<Dependency>)> {
	if entry.kind != KIND {
		return Err(Error::Invalid(
			"only a Playbook publishes a document digest".into(),
		));
	}
	let playbook = confirm(entry, shown, confirmation)?;
	if !playbook.violations().is_empty() {
		// The document rules already refuse it. Check 4 still runs; check 6
		// needs a Registry read of a document that is refused anyway, so its
		// verdict waits for a document that passes.
		let declared = seat_agents(&playbook)
			.into_iter()
			.map(|agent| EntityRef {
				id: agent.id,
				version: agent.version.unwrap_or_default(),
			})
			.collect::<Vec<_>>();
		return Err(refusal(
			playbook.publication_violations(is_built_in_agent, &declared),
		));
	}
	let (frozen, requested) = freeze_seats(scope, entry).await?;
	let playbook = document(&frozen, None)?;
	let graph = definitions::publication_graph(scope, &frozen, &requested, node).await?;
	// Only a seat's Agent that is itself a Listing is a declared dependency.
	let declared: Vec<EntityRef> = requested
		.iter()
		.filter(|reference| {
			graph.iter().any(|dependency| {
				dependency.reference == **reference && dependency.package.is_some()
			})
		})
		.cloned()
		.collect();
	let violations = playbook.publication_violations(is_built_in_agent, &declared);
	if !violations.is_empty() {
		return Err(refusal(violations));
	}
	Ok((frozen, graph))
}

/// The document a Playbook publication hashed, for a publication preview to
/// show the publisher what it will confirm. `None` for every other kind.
pub fn preview_digest(entry: &Entry) -> Option<String> {
	(entry.kind == KIND).then(|| document_digest(&entry.config))
}

/// Refuse a recalled Playbook version. A running Thread continues; this is
/// called at Thread start, at Duty Task start and in the Playbook search.
pub async fn playbook_usable(
	scope: &mut dyn PlaybookRecallScope,
	reference: &EntityRef,
) -> Result<()> {
	let Some(recall) = scope.recall_of(reference).await? else {
		return Ok(());
	};
	Err(Error::Invalid(recall.refusal(reference)))
}

/// The reason a Recall of any package kind gives, trimmed.
pub fn recall_reason(reason: &str) -> Result<&str> {
	let reason = reason.trim();
	if reason.is_empty() || reason.chars().count() > MAX_REASON_CHARS {
		return Err(Error::Invalid(format!(
			"a Recall gives a reason of 1 to {MAX_REASON_CHARS} characters"
		)));
	}
	Ok(reason)
}

/// Recall one exact published Playbook version, telling the Requester of every
/// Duty that starts new Tasks with it. A repeated Recall changes nothing and
/// records no second notice.
pub async fn recall(
	scope: &mut dyn PlaybookRecallScope,
	key: &str,
	reason: &str,
	recalled_by: &str,
	now: DateTime<Utc>,
) -> Result<PlaybookRecall> {
	let reason = recall_reason(reason)?;
	let Some(version) = scope.published_playbook(key).await? else {
		return Err(Error::NotFound("Playbook package".into()));
	};
	let recall = PlaybookRecall {
		package_id: version.package_id,
		version: version.version,
		reason: reason.to_owned(),
		recalled_at: now,
	};
	let (stored, recorded) = scope.record_recall(&recall, recalled_by).await?;
	if recorded {
		for duty in scope.duties_starting(&stored).await? {
			scope.notice_recall(&duty, &stored).await?;
		}
	}
	Ok(stored)
}

/// A publication refused by the document or the publication checks, in the
/// shape the web app shows: `violations: [{path, message, rule}]` whose paths
/// name the Task or seat (contract section 8).
fn refusal(violations: Vec<Violation>) -> Error {
	Error::InvalidDocument(violations)
}

#[cfg(test)]
mod tests;
