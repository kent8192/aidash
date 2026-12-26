//! Managed draft creation and editing preserve the current locked revision.
use super::{author_identity, authorize, target_enabled};
use crate::{
	Error, OutsideTx, Result,
	ports::registry::workbench::{DraftRepository, with_draft},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::registry::workbench::{
	CreateDraft, Draft, SaveDraft, check_content, new_draft_defaults,
};
use chrono::Utc;
use uuid::Uuid;

pub async fn create<R: DraftRepository>(
	repository: &R,
	outside: &mut OutsideTx,
	mut input: CreateDraft,
) -> Result<Draft> {
	let actor = repository.principal();
	let (tenant, owner) = author_identity(&actor, input.tenant.as_deref(), input.owner.as_deref())?;
	let id = Uuid::now_v7();
	if !input.entry.id.is_empty() {
		return Err(Error::Invalid("new draft must leave entry.id empty; use an authorized version flow for existing identities".into()));
	}
	input.entry.id = id.to_string();
	new_draft_defaults(&mut input.entry)?;
	check_content(&input.entry, &input.documents, &input.release_notes)?;
	let entry = serde_json::to_value(&input.entry)?;
	let documents = serde_json::to_value(&input.documents)?;
	with_draft(repository, outside, |scope, _within| {
		Box::pin(async move {
			target_enabled(scope, &tenant, &owner).await?;
			let prospective = Draft {
				id,
				tenant,
				owner,
				revision: 1,
				entry,
				documents,
				release_notes: input.release_notes,
				source_id: None,
				source_version: None,
				archived: false,
				updated_at: Utc::now(),
			};
			authorize(scope, &prospective, "agent_draft.create", false).await?;
			scope.insert(&prospective, &input.entry.id).await
		})
	})
	.await
}

pub async fn save<R: DraftRepository>(
	repository: &R,
	outside: &mut OutsideTx,
	id: Uuid,
	mut input: SaveDraft,
) -> Result<Draft> {
	with_draft(repository, outside, |scope, _within| {
		Box::pin(async move {
			let draft = scope.read(id, true).await?;
			authorize(scope, &draft, "agent_draft.write", true).await?;
			if draft.revision != input.expected_revision {
				return Err(Error::Conflict(
					"draft revision changed; local edits were not saved".into(),
				));
			}
			if draft.archived {
				return Err(Error::Conflict(
					"restore the archived draft before editing".into(),
				));
			}
			if input.entry.id != draft.entry["id"].as_str().unwrap_or_default() {
				return Err(Error::Invalid(
					"managed agent identity cannot change".into(),
				));
			}
			new_draft_defaults(&mut input.entry)?;
			check_content(&input.entry, &input.documents, &input.release_notes)?;
			let entry = serde_json::to_value(&input.entry)?;
			let documents = serde_json::to_value(&input.documents)?;
			scope
				.save_content(id, entry, documents, &input.release_notes)
				.await
		})
	})
	.await
}

use aidash_domain::{identity::Principal, registry::workbench::DraftPage};
pub async fn list<R: DraftRepository>(
	repository: &R,
	outside: &mut OutsideTx,
	page: DraftPage,
) -> Result<Vec<Draft>> {
	let actor = repository.principal();
	let mut cursor = match (page.before_updated_at, page.before_id) {
		(None, None) => None,
		(Some(updated_at), Some(id)) => Some((updated_at, id)),
		_ => {
			return Err(Error::Invalid(
				"draft cursor requires both timestamp and ID".into(),
			));
		}
	};
	// Drafts are Tenant content: a Deployment Administrator lists none (#484).
	let Principal::Subject { tenant, .. } = actor else {
		return Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed));
	};
	with_draft(repository, outside, |scope, _within| {
		Box::pin(async move {
			let mut visible = Vec::new();
			loop {
				let rows = scope.page(Some(tenant.as_str()), cursor).await?;
				let more = rows.len() == 100;
				cursor = rows.last().map(|row| (row.updated_at, row.id));
				for row in rows {
					match authorize(scope, &row, "agent_draft.read", true).await {
						Ok(()) => visible.push(row),
						Err(Error::ForbiddenBecause(_)) => {}
						Err(error) => return Err(error),
					}
					if visible.len() == 100 {
						break;
					}
				}
				if visible.len() == 100 || !more {
					break;
				}
			}
			Ok(visible)
		})
	})
	.await
}
pub async fn get<R: DraftRepository>(
	repository: &R,
	outside: &mut OutsideTx,
	id: Uuid,
) -> Result<Draft> {
	with_draft(repository, outside, |scope, _within| {
		Box::pin(async move {
			let draft = scope.read(id, false).await?;
			authorize(scope, &draft, "agent_draft.read", true).await?;
			Ok(draft)
		})
	})
	.await
}

use aidash_domain::registry::{Entry, workbench::RevisionInput};
use serde_json::json;
pub async fn duplicate<R: DraftRepository>(
	repository: &R,
	outside: &mut OutsideTx,
	id: Uuid,
	input: RevisionInput,
) -> Result<Draft> {
	let actor = repository.principal();
	with_draft(repository, outside, |scope, _within| {
		Box::pin(async move {
			let original = scope.read(id, true).await?;
			authorize(scope, &original, "agent_draft.read", true).await?;
			if original.revision != input.expected_revision {
				return Err(Error::Conflict("draft revision changed".into()));
			}
			if aidash_domain::registry::knowledge::contains_images(&original.documents) {
				return Err(Error::Invalid(
					"private reference images cannot be copied; register a new version from the originals"
						.into(),
				));
			}
			let id = Uuid::now_v7();
			let mut entry: Entry = serde_json::from_value(original.entry.clone())?;
			let source_id = entry.id.clone();
			let source_version = entry.version.clone();
			entry.id = id.to_string();
			entry.version = "1.0.0".into();
			entry.omit_explicit_prompt_cache();
			new_draft_defaults(&mut entry)?;
			let prospective = Draft {
				id,
				tenant: original.tenant.clone(),
				owner: match &actor {
					Principal::DeploymentAdministrator => return Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed)),
					Principal::Subject { subject, .. } => subject.clone(),
				},
				revision: 1,
				entry: serde_json::to_value(&entry)?,
				documents: original.documents.clone(),
				release_notes: String::new(),
				source_id: Some(source_id),
				source_version: Some(source_version),
				archived: false,
				updated_at: Utc::now(),
			};
			authorize(scope, &prospective, "agent_draft.create", false).await?;
			let copied = scope.insert(&prospective, &entry.id).await?;
			scope.append_event("agent_draft.duplicated", json!({"draft_id":id,"source_id":prospective.source_id,"source_version":prospective.source_version,"tenant":prospective.tenant})).await?;
			Ok(copied)
		})
	})
	.await
}
use super::owner_only;
use aidash_domain::registry::{
	knowledge::digest,
	workbench::{DraftShare, ShareInput},
};
pub async fn share<R: DraftRepository>(
	repository: &R,
	outside: &mut OutsideTx,
	id: Uuid,
	input: ShareInput,
) -> Result<Draft> {
	let actor = repository.principal();
	with_draft(repository, outside, |scope, _within| {
		Box::pin(async move {
			let draft = scope.read(id, true).await?;
			owner_only(&actor, &draft)?;
			authorize(scope, &draft, "agent_draft.share", false).await?;
			if draft.owner == input.subject {
				return Err(Error::Invalid("owner does not need a share".into()));
			}
			if input.enabled && draft.documents != json!([]) && !input.include_documents {
				return Err(Error::Invalid(
					"sharing this draft also shares its private documents; acknowledge include_documents"
						.into(),
				));
			}
			if input.enabled {
				target_enabled(scope, &draft.tenant, &input.subject).await?;
			}
			if input.enabled {
				scope
					.save_share(
						id,
						&input.subject,
						input.can_edit,
						&digest(&draft.documents),
					)
					.await?;
			} else {
				scope.remove_share(id, &input.subject).await?;
			}
			scope.append_event("agent_draft.share_changed", json!({"draft_id":id,"tenant":draft.tenant,"subject":input.subject,"enabled":input.enabled,"can_edit":input.can_edit})).await?;
			Ok(draft)
		})
	})
	.await
}
pub async fn shares<R: DraftRepository>(
	repository: &R,
	outside: &mut OutsideTx,
	id: Uuid,
) -> Result<Vec<DraftShare>> {
	let actor = repository.principal();
	let (draft, rows) = with_draft(repository, outside, |scope, _within| {
		Box::pin(async move {
			let draft = scope.read(id, false).await?;
			owner_only(&actor, &draft)?;
			authorize(scope, &draft, "agent_draft.share", false).await?;
			let rows = scope.shares(id).await?;
			Ok((draft, rows))
		})
	})
	.await?;
	let current_digest = digest(&draft.documents);
	Ok(rows
		.into_iter()
		.map(|row| DraftShare {
			subject: row.subject,
			can_edit: row.can_edit,
			documents_current: row.documents_digest == current_digest,
		})
		.collect())
}

use aidash_domain::registry::workbench::TransferInput;
pub async fn transfer<R: DraftRepository>(
	repository: &R,
	outside: &mut OutsideTx,
	id: Uuid,
	input: TransferInput,
) -> Result<Draft> {
	let actor = repository.principal();
	with_draft(repository, outside, |scope, _within| {
		Box::pin(async move {
			let draft = scope.read(id, true).await?;
			owner_only(&actor, &draft)?;
			authorize(scope, &draft, "agent_draft.transfer", false).await?;
			if draft.revision != input.expected_revision {
				return Err(Error::Conflict("draft revision changed".into()));
			}
			target_enabled(scope, &draft.tenant, &input.new_owner).await?;
			// Ownership supersedes a share. Retaining it would restore the former
			// owner's access after a later transfer.
			scope.remove_share(id, &input.new_owner).await?;
			scope.transfer(id, &input.new_owner).await?;
			scope
				.append_event(
					"agent_draft.owner_changed",
					json!({"draft_id":id,"tenant":draft.tenant,"from":draft.owner,"to":input.new_owner}),
				)
				.await?;
			scope.read(id, false).await
		})
	})
	.await
}

use aidash_domain::registry::workbench::ArchiveInput;
pub async fn archive<R: DraftRepository>(
	repository: &R,
	outside: &mut OutsideTx,
	id: Uuid,
	input: ArchiveInput,
) -> Result<Draft> {
	let actor = repository.principal();
	with_draft(repository, outside, |scope, _within| {
		Box::pin(async move {
			let draft = scope.read(id, true).await?;
			owner_only(&actor, &draft)?;
			authorize(scope, &draft, "agent_draft.archive", false).await?;
			if draft.revision != input.expected_revision {
				return Err(Error::Conflict("draft revision changed".into()));
			}
			scope.archive(id, input.archived).await?;
			scope
				.append_event(
					"agent_draft.archived_changed",
					json!({"draft_id":id,"tenant":draft.tenant,"archived":input.archived}),
				)
				.await?;
			scope.read(id, false).await
		})
	})
	.await
}

#[cfg(test)]
mod tests;
