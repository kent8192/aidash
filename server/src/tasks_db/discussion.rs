use super::*;
use aidash_domain::{
	Artifact, Message, Notice, RunInbox, WorkClaim,
	message::Author,
	notice::NoticeKind,
	work_claims::{ClaimedResource, WorkClaimRenewal},
};

use serde_json::{from_value, to_value};

pub(super) async fn load(
	tx: &mut Tx,
	state: &mut WorkspaceState,
	only: Option<TaskId>,
) -> Result<()> {
	let ws = state.workspace.id.get();
	let mut tasks = BTreeMap::new();
	for row in task_rows!(WorkClaims, field_task_id, tx, ws, only) {
		let task = TaskId::from(row.task_id);
		tasks.insert(row.id, task);
		state.task_mut(task)?.claims.push(WorkClaim {
			id: row.id.into(),
			workspace_id: row.workspace_id.into(),
			resource: ClaimedResource::new(
				task,
				row.resource_kind,
				row.resource_key,
				row.input_version,
			)?,
			holder_run_id: row.holder_run_id.into(),
			claim_generation: row.claim_generation.try_into()?,
			initial_granted_at: row.initial_granted_at,
			hard_cap_at: row.hard_cap_at,
			expires_at: row.expires_at,
			released_at: row.released_at,
			waiting_run_ids: row.waiting_run_ids.into_iter().map(Into::into).collect(),
		});
	}
	let mut renewals = if only.is_none() {
		WorkClaimRenewals::rows(tx, ws).await?
	} else if tasks.is_empty() {
		Vec::new()
	} else {
		WorkClaimRenewals::objects()
			.filter(WorkClaimRenewals::field_workspace_id().eq(ws))
			.filter(WorkClaimRenewals::field_claim_id().is_in(tasks.keys().copied()))
			.all_with_executor(tx)
			.await?
	};
	renewals.sort_unstable_by_key(|r| r.renewed_at);
	for row in renewals {
		let task = *tasks.get(&row.claim_id).ok_or_else(inconsistent)?;
		state.task_mut(task)?.renewals.push(WorkClaimRenewal {
			claim_id: row.claim_id.into(),
			claim_generation: row.claim_generation.try_into()?,
			progress_fingerprint: row.progress_fingerprint,
			counted_unit: row.counted_unit,
			counted_through: row.counted_through.map(number).transpose()?,
			renewed_at: row.renewed_at,
			expires_at: row.expires_at,
		});
	}
	let mut messages = task_rows!(Messages, field_task_id, tx, ws, only);
	messages.sort_unstable_by_key(|r| (r.task_seq, r.created_at, r.id));
	for row in messages {
		let author = match (row.author_kind.as_str(), row.author_id) {
			("person", Some(id)) => Author::Person(id.into()),
			("run", Some(id)) => Author::Run(id.into()),
			("system", None) => Author::System,
			_ => return Err(inconsistent()),
		};
		state.task_mut(row.task_id.into())?.messages.push(Message {
			id: row.id.into(),
			workspace_id: row.workspace_id.into(),
			task_id: row.task_id.into(),
			author,
			recipient_run_ids: row.recipient_run_ids.into_iter().map(Into::into).collect(),
			priority: row.priority.parse()?,
			reason: row.reason,
			task_seq: number(row.task_seq)?,
			goal_revision: row.goal_revision.map(TryInto::try_into).transpose()?,
			reply_to_id: row.reply_to_id.map(Into::into),
			board_kind: row.board_kind.map(TryInto::try_into).transpose()?,
			body: row.body,
			artifact_refs: from_value(row.artifact_refs)?,
			claim_id: row.claim_id.map(Into::into),
			created_at: row.created_at,
		});
	}
	let mut notices = task_rows!(RunNotices, field_task_id, tx, ws, only);
	notices.sort_unstable_by_key(|r| (r.task_seq, r.created_at, r.id));
	for row in notices {
		// A system warning without an original Message has only its audit row after expiry.
		let expired = row.payload.as_object().is_some_and(|p| p.is_empty());
		if expired && row.message_id.is_none() {
			continue;
		}
		let task = state.task_mut(row.task_id.into())?;
		let run = row.run_id.into();
		let task_seq = number(row.task_seq)?;
		let kind = if let Some(id) = row.message_id
			&& row.payload.get("excerpt").is_none()
		{
			let message = task
				.messages
				.binary_search_by_key(&task_seq, |m| m.task_seq)
				.ok()
				.and_then(|index| task.messages.get(index))
				.filter(|m| m.id.get() == id)
				.ok_or_else(inconsistent)?;
			if expired {
				// Keep the original link and outcome in Task views without repopulating
				// diagnostic text. A legacy mention need not have an explicit recipient.
				from_value(serde_json::json!({
					"kind": row.kind,
					"message_id": message.id,
					"author": message.author,
					"goal_revision": message.goal_revision,
					"excerpt": "",
				}))?
			} else {
				NoticeKind::of_message(message, run, message.reply_to_id.as_slice())
					.ok_or_else(inconsistent)?
			}
		} else {
			// Includes the original format, whose mentions did not carry explicit recipients.
			from_value(row.payload)?
		};
		let notice = Notice {
			id: row.id.into(),
			kind,
			task_seq,
			priority: row.priority.parse()?,
			reason: row.reason,
			delivery_state: row.delivery_state.parse()?,
			presented_at: row.presented_at,
			interrupted_at: row.interrupted_at,
			grouped_with: row.grouped_with.map(Into::into),
			created_at: row.created_at,
		};
		let inbox = task.inboxes.get_mut(&run).ok_or_else(inconsistent)?;
		if notice.presented_at.is_some() {
			inbox.presented.push(notice);
		} else {
			inbox.unread.push(notice);
		}
	}
	let mut artifacts = task_rows!(Artifacts, field_task_id, tx, ws, only);
	artifacts.sort_unstable_by_key(|r| (r.created_at, r.id, r.version));
	for row in artifacts {
		let s = state.task_mut(row.task_id.into())?;
		let artifact = Artifact {
			id: row.id.into(),
			workspace_id: row.workspace_id.into(),
			task_id: row.task_id.into(),
			name: row.name,
			version: row.version,
			sha256: row.sha256,
			size_bytes: row.size_bytes,
			storage_key: row.storage_key,
			media_type: row.media_type,
			author_run_id: row.author_run_id.into(),
			author_generation: row.author_generation.try_into()?,
			input_version: row.input_version,
			completed_range: row.completed_range.map(from_value).transpose()?,
			files_manifest: row.files_manifest.map(from_value).transpose()?,
			created_at: row.created_at,
		};
		if row.withdrawn_at.is_some() {
			s.withdrawn.insert(artifact.reference());
		}
		s.artifacts.push(artifact);
	}
	Ok(())
}

fn notice_row(inbox: &RunInbox, notice: &Notice) -> Result<RunNotices> {
	let mut payload = to_value(&notice.kind)?;
	// Reconstruct excerpts from the authorized Message. Old addressed-only-by-text
	// deliveries must remain readable even after their first post-upgrade update.
	let message_id = notice.kind.message_id().map(Into::into);
	if message_id.is_some() && notice.task_seq > 0 {
		payload
			.as_object_mut()
			.ok_or_else(inconsistent)?
			.remove("excerpt");
	}
	Ok(RunNotices {
		id: notice.id.get(),
		workspace_id: inbox.workspace_id.get(),
		task_id: inbox.task_id.get(),
		run_id: inbox.run_id.get(),
		kind: payload["kind"]
			.as_str()
			.ok_or_else(inconsistent)?
			.to_owned(),
		message_id,
		payload,
		task_seq: number(notice.task_seq)?,
		priority: notice.priority.to_string(),
		reason: notice.reason.clone(),
		delivery_state: notice.delivery_state.to_string(),
		interrupted_at: notice.interrupted_at,
		grouped_with: notice.grouped_with.map(|id| id.get()),
		created_at: notice.created_at,
		presented_at: notice.presented_at,
	})
}

async fn save_notices(tx: &mut Tx, old: Option<&TaskState>, s: &TaskState) -> Result<()> {
	for (id, inbox) in &s.inboxes {
		let prior = old.and_then(|p| p.inboxes.get(id));
		if prior.is_some_and(|i| i.unread == inbox.unread && i.presented == inbox.presented) {
			continue;
		}
		let known: BTreeMap<_, _> = prior
			.into_iter()
			.flat_map(|i| i.unread.iter().chain(&i.presented))
			.map(|n| (n.id, n))
			.collect();
		for notice in inbox.unread.iter().chain(&inbox.presented) {
			match known.get(&notice.id) {
				None => notice_row(inbox, notice)?.add(tx).await?,
				Some(original) if **original != *notice => {
					// Only delivery metadata changes. Preserve legacy diagnostic payloads.
					RunNotices::objects()
						.filter(RunNotices::field_workspace_id().eq(inbox.workspace_id.get()))
						.filter(RunNotices::field_id().eq(notice.id.get()))
						.update_fields_with_conn(
							tx,
							[
								RunNotices::field_priority().assign(notice.priority.to_string()),
								RunNotices::field_delivery_state()
									.assign(notice.delivery_state.to_string()),
								RunNotices::field_presented_at().assign(notice.presented_at),
								RunNotices::field_interrupted_at().assign(notice.interrupted_at),
								RunNotices::field_grouped_with()
									.assign(notice.grouped_with.map(|id| id.get())),
							],
						)
						.await?;
				}
				Some(_) => {}
			}
		}
	}
	Ok(())
}

pub(super) async fn save(
	tx: &mut Tx,
	old: Option<&TaskState>,
	s: &TaskState,
	now: Time,
) -> Result<()> {
	for (index, claim) in s.claims.iter().enumerate() {
		let prior = old.and_then(|p| p.claims.get(index));
		if prior == Some(claim) {
			continue;
		}
		let row = WorkClaims {
			id: claim.id.get(),
			workspace_id: claim.workspace_id.get(),
			task_id: claim.resource.task_id.get(),
			resource_kind: claim.resource.resource_kind.clone(),
			resource_key: claim.resource.resource_key.clone(),
			input_version: claim.resource.input_version.clone(),
			holder_run_id: claim.holder_run_id.get(),
			claim_generation: claim.claim_generation.get(),
			// All three timestamps came from one database-clock reading
			// passed to WorkClaim::grant. A renewal never rebases the cap.
			initial_granted_at: claim.initial_granted_at,
			hard_cap_at: claim.hard_cap_at,
			expires_at: claim.expires_at,
			released_at: claim.released_at,
			waiting_run_ids: claim.waiting_run_ids.iter().map(|r| r.get()).collect(),
			updated_at: now,
		};
		if prior.is_none() {
			row.add(tx).await?;
		} else {
			row.put(tx).await?;
		}
	}
	for renewal in s.renewals.iter().skip(old.map_or(0, |p| p.renewals.len())) {
		WorkClaimRenewals {
			workspace_id: s.task.workspace_id.get(),
			claim_id: renewal.claim_id.get(),
			claim_generation: renewal.claim_generation.get(),
			progress_fingerprint: renewal.progress_fingerprint.clone(),
			counted_unit: renewal.counted_unit.clone(),
			counted_through: renewal.counted_through.map(number).transpose()?,
			renewed_at: renewal.renewed_at,
			expires_at: renewal.expires_at,
		}
		.add(tx)
		.await?;
	}
	for message in s.messages.iter().skip(old.map_or(0, |p| p.messages.len())) {
		let (kind, author_id) = match message.author {
			Author::Person(id) => ("person", Some(id.get())),
			Author::Run(id) => ("run", Some(id.get())),
			Author::System => ("system", None),
		};
		Messages {
			id: message.id.get(),
			workspace_id: message.workspace_id.get(),
			task_id: message.task_id.get(),
			author_kind: kind.into(),
			author_id,
			recipient_run_ids: message
				.recipient_run_ids
				.iter()
				.map(|id| id.get())
				.collect(),
			priority: message.priority.to_string(),
			reason: message.reason.clone(),
			goal_revision: message.goal_revision.map(|r| r.get()),
			task_seq: number(message.task_seq)?,
			stream_seq: 0,
			reply_to_id: message.reply_to_id.map(Into::into),
			board_kind: message.board_kind.map(|k| k.to_string()),
			body: message.body.clone(),
			artifact_refs: to_value(&message.artifact_refs)?,
			claim_id: message.claim_id.map(Into::into),
			created_at: message.created_at,
		}
		.add(tx)
		.await?;
	}
	for (i, artifact) in s.artifacts.iter().enumerate() {
		let reference = artifact.reference();
		let withdrawn = s.withdrawn.contains(&reference);
		let new = old.is_none_or(|p| i >= p.artifacts.len());
		if !new && (!withdrawn || old.is_some_and(|p| p.withdrawn.contains(&reference))) {
			continue;
		}
		let row = Artifacts {
			id: artifact.id.get(),
			workspace_id: artifact.workspace_id.get(),
			task_id: artifact.task_id.get(),
			name: artifact.name.clone(),
			version: artifact.version,
			sha256: artifact.sha256.clone(),
			size_bytes: artifact.size_bytes,
			storage_key: artifact.storage_key.clone(),
			media_type: artifact.media_type.clone(),
			author_run_id: artifact.author_run_id.get(),
			author_generation: artifact.author_generation.get(),
			input_version: artifact.input_version.clone(),
			completed_range: artifact
				.completed_range
				.as_ref()
				.map(to_value)
				.transpose()?,
			files_manifest: artifact.files_manifest.as_ref().map(to_value).transpose()?,
			created_at: artifact.created_at,
			withdrawn_at: withdrawn.then_some(now),
		};
		if new {
			row.add(tx).await?;
		} else {
			row.put(tx).await?;
		}
	}
	save_notices(tx, old, s).await
}
