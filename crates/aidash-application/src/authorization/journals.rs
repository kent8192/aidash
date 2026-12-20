//! Durable read provenance and remote-grant disclosure preserve all source requirements.
use crate::{
	Error, Result,
	ports::authorization::journals::{GrantJournalScope, ReadJournalScope, ReadMembership},
};
use aidash_domain::{
	ThreadSnapshot,
	provenance::{Content, ContentKind, Ledger, shows},
	registry::Entry,
	semantic::Failure,
};
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;
pub async fn track_snapshot(
	scope: &mut dyn ReadJournalScope,
	snapshot: &ThreadSnapshot,
) -> Result<()> {
	let (read_run, read_grant) = scope.membership();
	let membership = match (read_run, read_grant) {
		(Some(run), None) => ReadMembership::Run(run),
		(None, Some(grant)) => ReadMembership::RemoteGrant(grant),
		(None, None) => return Ok(()),
		(Some(_), Some(_)) => {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
	};
	let mut sources: BTreeSet<(String, Uuid)> = snapshot
		.tasks
		.iter()
		.map(|r| ("task".into(), r.id))
		.chain(snapshot.messages.iter().map(|r| ("message".into(), r.id)))
		.collect();
	let id = |value: &Value| value.as_str().and_then(|s| s.parse::<Uuid>().ok());
	if !snapshot.events.is_empty() {
		sources.insert(("workspace_events".into(), snapshot.thread.id));
	}
	// A message may name a Run of another Thread, as a Subnode member's message
	// to its creator does. Provenance resolves a source Run in this Thread only,
	// so recording that Run would invalidate every later check of these reads.
	let message_runs: Vec<Uuid> = snapshot
		.events
		.iter()
		.filter(|event| event.kind == "message.created")
		.filter_map(|event| id(&event.data["run_id"]))
		.collect::<BTreeSet<_>>()
		.into_iter()
		.collect();
	let local_message_runs: BTreeSet<Uuid> = if message_runs.is_empty() {
		BTreeSet::new()
	} else {
		scope
			.runs_in_thread(snapshot.thread.id, &message_runs)
			.await?
			.into_iter()
			.collect()
	};
	for event in &snapshot.events {
		let source = if event.kind.starts_with("conversation.") {
			id(&event.data["id"]).map(|id| ("conversation", id))
		} else if event.kind.starts_with("generation.") {
			id(&event.data["id"]).map(|id| ("generation", id))
		} else if event.kind == "execution.created" {
			id(&event.data["id"]).map(|id| ("run", id))
		} else {
			id(&event.data["run_id"])
				.filter(|run| event.kind != "message.created" || local_message_runs.contains(run))
				.map(|id| ("run", id))
		};
		if let Some((kind, id)) = source
			&& (kind != "run" || Some(id) != read_run)
		{
			sources.insert((kind.into(), id));
		}
		if read_run.is_some() && event.kind.starts_with("task.") {
			if let Some(task) = super::projection::event_task_id(event) {
				sources.insert(("task".into(), task));
			}
			if let Some(message) = id(&event.data["message_id"]) {
				sources.insert(("message".into(), message));
			}
		}
		// Reply threads are gone (#1008), but events recorded before then may
		// still say a thread was opened on a root message: that reads the root.
		if event.kind == "message.created" || event.kind == "message.thread_opened" {
			if let Some(id) = id(&event.data["id"]) {
				sources.insert(("message".into(), id));
			} else if event.kind == "message.created" {
				let ids = scope
					.legacy_messages(
						event.thread_id,
						event.data["sender"].as_str(),
						event.data["content"].as_str(),
					)
					.await?;
				sources.extend(ids.into_iter().map(|id| ("message".into(), id)));
			}
		}
	}
	if let ReadMembership::Run(run) = membership {
		let ledger = scope.ledger(run).await?;
		filter_sources_by_ledger(&ledger, &mut sources);
	}
	scope
		.record_sources(
			membership,
			snapshot.thread.id,
			&sources.into_iter().collect::<Vec<_>>(),
		)
		.await
}

fn filter_sources_by_ledger(ledger: &Ledger, sources: &mut BTreeSet<(String, Uuid)>) {
	sources.retain(|(kind, id)| {
		ContentKind::parse(kind).is_some_and(|kind| shows(ledger, &Content::new(kind, *id)))
	});
}
pub async fn track_registry(scope: &mut dyn ReadJournalScope, entries: &[Entry]) -> Result<()> {
	let (read_run, _) = scope.membership();
	let Some(run) = read_run else {
		return Ok(());
	};
	scope
		.record_registry(
			run,
			entries.iter().map(|entry| entry.id.clone()).collect(),
			entries.iter().map(|entry| entry.version.clone()).collect(),
		)
		.await
}
pub async fn grant_reads_visible(scope: &mut dyn GrantJournalScope, grant: Uuid) -> Result<bool> {
	match scope.remote_semantic_sources(grant).await {
		Ok(()) => {}
		Err(Error::Forbidden(_) | Error::RemoteSemantic(Failure::Invalidated)) => return Ok(false),
		Err(error) => return Err(error),
	}
	let mut pending = vec![];
	for (thread, kind, id) in scope.sources(grant).await? {
		if !scope
			.source_visible(thread, &kind, id, &mut pending)
			.await?
		{
			return Ok(false);
		}
	}
	for run in pending {
		if !scope.run_reads(run).await? {
			return Ok(false);
		}
	}
	Ok(true)
}
#[cfg(test)]
mod tests;

/// Empty child pages do not need a new durable journal commit.
pub async fn track_tasks(
	scope: &mut dyn ReadJournalScope,
	thread: Uuid,
	tasks: &[Uuid],
) -> Result<()> {
	if tasks.is_empty() {
		return Ok(());
	}
	let membership = match scope.membership() {
		(Some(run), None) => ReadMembership::Run(run),
		(None, Some(grant)) => ReadMembership::RemoteGrant(grant),
		(None, None) => return Ok(()),
		(Some(_), Some(_)) => {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		}
	};
	let mut sources: Vec<(String, Uuid)> = tasks.iter().map(|id| ("task".into(), *id)).collect();
	if let ReadMembership::Run(run) = membership {
		let ledger = scope.ledger(run).await?;
		sources.retain(|(_, id)| shows(&ledger, &Content::new(ContentKind::Task, *id)));
		if sources.is_empty() {
			return Ok(());
		}
	}
	scope.record_sources(membership, thread, &sources).await
}
