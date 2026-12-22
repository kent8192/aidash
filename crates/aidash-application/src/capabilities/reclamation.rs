//! Committed ownership and expiry drive reclamation; revoked users gain no read authority.
use crate::{
	Error, Result,
	ports::capabilities::{
		reclamation::{ReclamationRepository, ReclamationScope},
		runner::RunnerTransport,
	},
};
use aidash_domain::capabilities::{
	operations::MountedFile as FileEntry, reclamation::provisional_kind, records::Record,
};
use chrono::Utc;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(PartialEq)]
struct PendingReferenceRelease {
	revision: i64,
	instance: Value,
	operation: Uuid,
	dispatch_pending: bool,
	original: Value,
	document_job: Value,
}

fn reference_removing(record: &Record, expired: bool) -> bool {
	record.kind == "reference"
		&& (record.state == "revoked"
			|| (expired && matches!(record.state.as_str(), "uploading" | "extracting" | "failed")))
}

fn pending_reference_release(
	record: &Record,
	expired: bool,
) -> Result<Option<PendingReferenceRelease>> {
	if !reference_removing(record, expired)
		|| record.data["operation_id"].is_null()
		|| record.data["instance"].is_null()
		|| record.data["runner_released"] == true
	{
		return Ok(None);
	}
	let operation: Uuid = serde_json::from_value(record.data["operation_id"].clone())?;
	Ok(Some(PendingReferenceRelease {
		revision: record.revision,
		instance: record.data["instance"].clone(),
		operation,
		dispatch_pending: record.data["dispatch_pending"] == true,
		original: record.data["original"].clone(),
		document_job: record.data["document_job"].clone(),
	}))
}

pub async fn reclaim(
	repository: &dyn ReclamationRepository,
	runner: &dyn RunnerTransport,
	id: Uuid,
) -> Result<()> {
	let mut scope = repository.begin().await?;
	let mut release = None;
	let result = async {
		let loaded = scope.load(id).await?;
		let expired = loaded.expires_at.is_some_and(|at| at <= Utc::now());
		release = pending_reference_release(&loaded, expired)?;
		if release.is_some() {
			return Ok(true);
		}
		reclaim_loaded(&mut *scope, loaded).await
	}
	.await;
	scope.finish(result).await?;
	let Some(pending) = release else {
		return Ok(());
	};

	let path = super::extraction::path(pending.operation);
	let mut undispatched_absent = false;
	if !pending.document_job.is_object() {
		// A row from before the isolated-profile cutover (ADR 0237). No Runner
		// route can start it any more, so an absence this Runner verifies
		// settles it; work the Runner still holds, or a Runner refusing until
		// its drain, keeps the row and its bytes.
		if runner.request("GET", &path, None).await?["status"] != "absent" {
			return Err(Error::Conflict("EXTRACTOR_STOP_PENDING".into()));
		}
	} else {
		let body = super::extraction::cancel_body(&json!({
			"instance": pending.instance,
			"document_job": pending.document_job,
		}))?;
		let observed = runner
			.request("POST", &format!("{path}/cancel"), Some(&body))
			.await?;
		undispatched_absent = observed["status"] == "absent" && pending.dispatch_pending;
		if observed["termination_confirmed"] != true && !undispatched_absent {
			return Err(Error::Conflict("EXTRACTOR_STOP_PENDING".into()));
		}
		if !undispatched_absent && observed["acknowledged"] != true {
			let receipt = super::extraction::verify(pending.operation, observed)?;
			let proof = super::extraction::proof(
				receipt["result_digest"].as_str().ok_or(Error::Forbidden)?,
			);
			if runner
				.request("POST", &format!("{path}/ack"), Some(&proof))
				.await?["acknowledged"]
				!= true
			{
				return Err(Error::Conflict("EXTRACTOR_STOP_PENDING".into()));
			}
		}
	}

	let mut scope = repository.begin().await?;
	let result = async {
		let mut loaded = scope.load(id).await?;
		let expired = loaded.expires_at.is_some_and(|at| at <= Utc::now());
		if pending_reference_release(&loaded, expired)?.as_ref() != Some(&pending) {
			return Ok(false);
		}
		if undispatched_absent {
			// This committed intent was never submitted to the runner, so a
			// verified absence is terminal and needs no acknowledgement.
			loaded.data["dispatch_pending"] = json!(false);
		}
		loaded.data["runner_released"] = json!(true);
		reclaim_loaded(&mut *scope, loaded).await
	}
	.await;
	scope.finish(result).await
}

async fn reclaim_loaded(scope: &mut dyn ReclamationScope, mut record: Record) -> Result<bool> {
	let expired = record.expires_at.is_some_and(|at| at <= Utc::now());
	let mut files = vec![];
	let mut release_quota = 0;
	match record.kind.as_str() {
		"transfer_out" => {
			if record.data["objects_released"] == true
				|| record.data["receipt_retained"] == true
				|| !(expired || matches!(record.state.as_str(), "delivered" | "blocked"))
			{
				return Ok(false);
			}
			if record.data["receipt"].is_object() {
				// A delivered receipt keeps its source snapshots until the
				// owning record is removed.
				record.data["receipt_retained"] = json!(true);
			} else {
				files = serde_json::from_value::<Vec<FileEntry>>(
					record.data["description"]["files"].clone(),
				)?;
				scope
					.release_transfer_refs(&record.tenant, record.id)
					.await?;
				if expired && !matches!(record.state.as_str(), "delivered" | "blocked") {
					record.state = if record.data["commit_attempted"] == true {
						"expired_unconfirmed"
					} else {
						"expired"
					}
					.into();
				}
				record.data["objects_released"] = json!(true);
			}
		}
		"transfer_in" => {
			if record.data["objects_released"] == true || !(expired || record.state == "committed")
			{
				return Ok(false);
			}
			for value in record.data["chunks"]
				.as_object()
				.ok_or(Error::Forbidden)?
				.values()
			{
				files.push(serde_json::from_value::<FileEntry>(value.clone())?);
			}
			let reserved = record.data["reserved"].as_i64().ok_or(Error::Forbidden)?;
			release_quota = reserved;
			if record.state != "committed" {
				record.state = "expired".into();
			}
			record.data["reserved"] = json!(0);
			record.data["chunks"] = json!({});
			record.data["objects_released"] = json!(true);
		}
		"reference" => {
			let removing = reference_removing(&record, expired);
			if !removing && !matches!(record.state.as_str(), "ready" | "extracting") {
				return Ok(false);
			}
			// Only pre-tus References own staging chunks.
			if let Some(chunks) = record.data.get_mut("chunks") {
				for chunk in chunks.as_array().ok_or(Error::Forbidden)? {
					files.push(serde_json::from_value::<FileEntry>(chunk["file"].clone())?);
				}
				*chunks = json!([]);
			}
			if removing {
				let mut pending = false;
				for key in ["original", "extraction"] {
					if let Some(file) =
						serde_json::from_value::<Option<FileEntry>>(record.data[key].clone())?
					{
						if scope.object_named(&record.tenant, file.file_id).await? {
							pending = true;
							continue;
						}
						files.push(file);
					}
					record.data[key] = Value::Null;
				}
				if record.state != "revoked" && !pending {
					record.state = "expired".into();
				}
				if !pending {
					record.expires_at = None;
				}
				record.data["objects_released"] = json!(!pending);
			}
		}
		"page_images" => {
			// A page image cache gone unused past its expiry releases its
			// objects; drawing a page again starts it anew (#1168).
			if !expired || record.state != "ready" {
				return Ok(false);
			}
			if let Some(images) = record.data["images"].as_object() {
				for image in images.values() {
					files.push(serde_json::from_value::<FileEntry>(image.clone())?);
				}
			}
			record.data["images"] = json!({});
			record.data["objects_released"] = json!(true);
			record.state = "expired".into();
			record.expires_at = None;
		}
		_ => return Err(Error::Forbidden),
	}
	for file in files {
		// A transfer/reference record may delete its own provisional objects
		// only. Final receiver-area objects never match this guard.
		let kind = scope.object_kind(file.file_id, &record.tenant).await?;
		if let Some(kind) = kind {
			let expected = provisional_kind(&record.kind, &kind);
			if !expected {
				return Err(Error::Forbidden);
			}
			scope.erase(&record.tenant, file.file_id).await?;
		}
	}
	scope.update(&mut record).await?;
	if release_quota > 0 {
		scope.release_quota(&record.tenant, release_quota).await?;
	}
	Ok(true)
}
async fn working_objects(repository: &dyn ReclamationRepository, cursor: &mut Uuid) -> Result<()> {
	let ids = repository.working(*cursor).await?;
	if ids.is_empty() {
		*cursor = Uuid::nil();
	}
	for id in ids {
		*cursor = id;
		let mut scope = repository.begin().await?;
		if let Some(tenant) = scope.working_tenant(id).await? {
			scope.erase(&tenant, id).await?;
		}
		scope.finish(Ok(true)).await?;
	}
	Ok(())
}
#[derive(Default)]
pub struct Cursor {
	journal: Uuid,
	records: Uuid,
	working: Uuid,
}
pub async fn sweep(
	repository: &dyn ReclamationRepository,
	runner: &dyn RunnerTransport,
	cursor: &mut Cursor,
) -> Result<()> {
	if let Err(error) = working_objects(repository, &mut cursor.working).await {
		tracing::warn!(%error,"superseded working bytes reclamation pending");
	}
	if let Err(error) = repository.journal(&mut cursor.journal).await {
		tracing::warn!(%error, "Journal kernel reclamation pending");
	}
	if let Err(error) = repository.orphans().await {
		tracing::warn!(%error,"object ownership reconciliation pending");
	}
	if let Err(error) = repository.expire_previews().await {
		tracing::warn!(%error,"preview ticket and session expiry pending");
	}
	let ids = repository.retained(cursor.records).await?;
	if ids.is_empty() {
		cursor.records = Uuid::nil();
	}
	for id in ids {
		cursor.records = id;
		if let Err(error) = Box::pin(reclaim(repository, runner, id)).await {
			tracing::warn!(%id,%error,"retained object reconciliation pending");
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests;
