//! A Runner archive and a Tenant checkpoint are separate copies. Keep their
//! history even when pruning reuses the Stint id for a replacement archive.
use super::*;
use crate::apps::execution::models::task_pods::{LayerCapture, LayerCheckpoint, SpaceBaseBlob};
use crate::database::native::Transaction;
use aidash_domain::capabilities::Digest;
use aidash_integrations::runner::{PriorPod, RunnerHttp};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeSet, HashSet};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _, AsyncWriteExt as _};

#[derive(Deserialize)]
pub(super) struct Part {
	digest: String,
	bytes: u64,
}

#[derive(Deserialize, Clone, Copy, PartialEq)]
pub(super) struct Versions {
	base: Uuid,
	inherited: Option<Uuid>,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Claim {
	Missing,
	Legacy,
	Original,
	Unidentified,
	Unbound,
}

#[derive(Deserialize)]
pub(super) struct Inventory {
	pub claim: Claim,
	data: Option<Part>,
	marker: Option<Part>,
	verified: bool,
	versions: Option<Versions>,
}

pub(super) async fn inspect(
	runner: &RunnerHttp,
	binding: &TaskPlacement,
	stint: Uuid,
) -> Result<Inventory> {
	let reply = runner
		.inspect_checkpoint(binding, stint)
		.await
		.map_err(Error::from)?;
	// An older or incomplete reply is never proof that either file is absent.
	if reply.get("data").is_none() || reply.get("marker").is_none() {
		return Err(Error::Invalid("incomplete Task Layer inventory".into()));
	}
	let inventory: Inventory = serde_json::from_value(reply)?;
	if inventory.verified && (inventory.data.is_none() || inventory.marker.is_none()) {
		return Err(Error::Invalid(
			"incomplete verified Task Layer archive".into(),
		));
	}
	Ok(inventory)
}

/// What a replaced Pod's folder holds for one Stint. `None` confirms that the
/// folder is gone (#1710 decision 7).
async fn inspect_prior(
	runner: &RunnerHttp,
	binding: &TaskPlacement,
	prior: PriorPod,
	stint: Uuid,
) -> Result<Option<Archive>> {
	let reply = runner
		.inspect_prior_checkpoint(binding, prior, stint)
		.await
		.map_err(Error::from)?;
	match reply.get("pod").and_then(serde_json::Value::as_str) {
		Some("absent") => return Ok(None),
		Some("present") => {}
		_ => return Err(Error::Invalid("incomplete prior Pod inventory".into())),
	}
	if reply.get("data").is_none() || reply.get("marker").is_none() {
		return Err(Error::Invalid("incomplete prior Pod inventory".into()));
	}
	let archive: Archive = serde_json::from_value(reply)?;
	if archive.verified && (archive.data.is_none() || archive.marker.is_none()) {
		return Err(Error::Invalid(
			"incomplete verified Task Layer archive".into(),
		));
	}
	Ok(Some(archive))
}

/// The files of one Stint's Runner archive.
#[derive(Deserialize)]
struct Archive {
	data: Option<Part>,
	marker: Option<Part>,
	verified: bool,
	versions: Option<Versions>,
}

fn parse_digest(value: &str) -> Result<Digest> {
	value
		.parse()
		.map_err(|_| Error::Invalid("invalid Task Layer digest".into()))
}

/// Copy untrusted bytes without unpacking the archive or interpreting a damaged marker.
/// `prior` reads the archive a replaced Pod left on the Runner (#1710).
#[allow(clippy::too_many_arguments)]
pub(super) async fn copy_part(
	store: &Store,
	tx: &mut Transaction,
	layer: &TaskLayer,
	binding: &TaskPlacement,
	prior: Option<PriorPod>,
	stint: Uuid,
	part: Part,
	marker: bool,
) -> Result<String> {
	let runner = crate::bootstrap::operation_runner(store)?;
	let downloaded = download_part(&runner, binding, prior, stint, part, marker).await?;
	store_part(store, tx, &layer.tenant, downloaded).await
}

/// A verified Runner part held in a local temporary file, not yet stored.
pub(super) struct Downloaded {
	digest: Digest,
	hash: String,
	bytes: u64,
	file: tokio::fs::File,
}

/// Download and verify a part without touching the database, so callers can
/// keep Runner I/O outside their row locks (#1578).
/// `prior` reads the archive a replaced Pod left on the Runner (#1710).
pub(super) async fn download_part(
	runner: &RunnerHttp,
	binding: &TaskPlacement,
	prior: Option<PriorPod>,
	stint: Uuid,
	part: Part,
	marker: bool,
) -> Result<Downloaded> {
	let digest = parse_digest(&part.digest)?;
	let mut file = tokio::fs::File::from_std(tempfile::tempfile()?);
	let mut sha = Sha256::new();
	let mut offset = 0;
	while offset < part.bytes {
		let chunk = match prior {
			Some(prior) => {
				runner
					.prior_chunk(binding, prior, stint, offset, marker)
					.await
			}
			None if marker => runner.marker_chunk(binding, stint, offset).await,
			None => runner.checkpoint_chunk(binding, stint, offset).await,
		}
		.map_err(Error::from)?;
		if chunk.is_empty() || chunk.len() as u64 > part.bytes - offset {
			return Err(Error::Invalid("truncated Task Layer archive".into()));
		}
		offset += chunk.len() as u64;
		sha.update(&chunk);
		file.write_all(&chunk).await?;
	}
	if Digest::from_bytes(sha.finalize().into()) != digest {
		return Err(Error::Invalid("Task Layer checksum mismatch".into()));
	}
	file.rewind().await?;
	Ok(Downloaded {
		digest,
		hash: part.digest,
		bytes: part.bytes,
		file,
	})
}

pub(super) async fn store_part(
	store: &Store,
	tx: &mut Transaction,
	tenant: &str,
	part: Downloaded,
) -> Result<String> {
	bases::store_content(
		store,
		tx,
		tenant,
		part.digest,
		part.bytes,
		Box::pin(part.file),
	)
	.await?;
	Ok(part.hash)
}

pub(super) async fn history(tx: &mut Transaction, layer: &TaskLayer) -> Result<Vec<LayerCapture>> {
	Ok(LayerCapture::objects()
		.filter(LayerCapture::field_layer_id().eq(layer.id))
		.filter(LayerCapture::field_tenant().eq(layer.tenant.clone()))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?)
}

/// Preserve the original binding of a Stint, including when an old delivery
/// finishes after the Pod advanced. Legacy metadata leaves the versions unknown.
pub(super) fn record(
	event: &LayerCheckpoint,
	kind: &str,
	digest: Option<String>,
	versions: Option<Versions>,
) -> LayerCapture {
	LayerCapture::build()
		.id(Uuid::new_v4())
		.tenant(event.tenant.clone())
		.scratch_space_id(event.scratch_space_id)
		.layer(event.layer_id)
		.stint_id(event.id)
		.pod_id(event.pod_id)
		.pod_generation(event.pod_generation)
		.task_generation(event.task_generation)
		.kind(kind.to_owned())
		.digest(digest)
		.base_version_id(versions.map(|v| v.base))
		.inherited_version_id(versions.and_then(|v| v.inherited))
		.captured_at(event.ended_at)
		.finish()
}

/// Replacing an archive must never combine two different placement fences.
pub(super) async fn requeue(
	tx: &mut Transaction,
	layer: &TaskLayer,
	pod: &TaskPod,
	event: &mut LayerCheckpoint,
) -> Result<()> {
	if event.digest.is_some() || event.pod_id != pod.id {
		let mut captures = history(tx, layer).await?;
		let kind = if event.digest.is_some() {
			"verified"
		} else {
			"uncaptured"
		};
		remember(
			tx,
			&mut captures,
			record(event, kind, event.digest.clone(), None),
		)
		.await?;
	}
	event.digest = None;
	event.state = "pending".into();
	event.task_generation = layer.task_generation;
	event.pod_id = pod.id;
	event.pod_generation = pod.generation;
	event.retry_at = Utc::now();
	LayerCheckpoint::objects()
		.save_with_executor(&mut **tx, event)
		.await
		.map_err(DbError::from)?;
	Ok(())
}

pub(super) async fn remember(
	tx: &mut Transaction,
	history: &mut Vec<LayerCapture>,
	capture: LayerCapture,
) -> Result<()> {
	if history.iter().any(|c| {
		c.stint_id == capture.stint_id
			&& c.pod_id == capture.pod_id
			&& c.pod_generation == capture.pod_generation
			&& c.digest == capture.digest
			&& c.kind == capture.kind
			&& (capture.base_version_id.is_none()
				|| (c.base_version_id == capture.base_version_id
					&& c.inherited_version_id == capture.inherited_version_id))
	}) {
		return Ok(());
	}
	LayerCapture::objects()
		.insert_with_executor(&mut **tx, &capture)
		.await
		.map_err(DbError::from)?;
	history.push(capture);
	Ok(())
}

async fn available(store: &Store, tenant: &str, hash: &str) -> Result<bool> {
	let digest = parse_digest(hash)?;
	let Some(mut reader) = store
		.capabilities
		.blob_store()
		.await?
		.get(tenant, digest, None)
		.await?
	else {
		return Ok(false);
	};
	let mut sha = Sha256::new();
	let mut buffer = vec![0; 64 * 1024];
	loop {
		let size = reader.read(&mut buffer).await?;
		if size == 0 {
			break;
		}
		sha.update(&buffer[..size]);
	}
	if Digest::from_bytes(sha.finalize().into()) != digest {
		return Err(Error::Invalid("stored Task Layer checksum mismatch".into()));
	}
	Ok(true)
}

async fn verify_versions(
	store: &Store,
	tx: &mut Transaction,
	layer: &TaskLayer,
	history: &[LayerCapture],
) -> Result<()> {
	let versions: BTreeSet<_> = history
		.iter()
		.flat_map(|c| [c.base_version_id, c.inherited_version_id])
		.flatten()
		.collect();
	let mut blobs = HashSet::new();
	for id in versions {
		let version = SpaceBaseVersion::objects()
			.filter(SpaceBaseVersion::field_id().eq(id))
			.filter(SpaceBaseVersion::field_scratch_space_id().eq(layer.scratch_space_id))
			.filter(SpaceBaseVersion::field_tenant().eq(layer.tenant.clone()))
			.all_with_executor(&mut **tx)
			.await
			.map_err(DbError::from)?
			.pop()
			.ok_or_else(|| Error::Conflict("checkpoint base version unavailable".into()))?;
		blobs.insert(version.digest);
		for member in SpaceBaseBlob::objects()
			.filter(SpaceBaseBlob::field_version_id().eq(id))
			.all_with_executor(&mut **tx)
			.await
			.map_err(DbError::from)?
		{
			blobs.insert(member.digest);
		}
	}
	for digest in blobs {
		if !available(store, &layer.tenant, &digest).await? {
			return Err(Error::Conflict(
				"checkpoint base content unavailable".into(),
			));
		}
	}
	Ok(())
}

/// A Runner part may be released only after an earlier transaction committed
/// its Tenant copy and the stored bytes still verify. A lost copy is imported
/// again instead.
async fn durable(
	store: &Store,
	layer: &TaskLayer,
	committed: &HashSet<(Uuid, String)>,
	checked: &mut HashSet<String>,
	stint: Uuid,
	part: &Part,
) -> Result<bool> {
	if !committed.contains(&(stint, part.digest.clone())) {
		return Ok(false);
	}
	if checked.contains(&part.digest) {
		return Ok(true);
	}
	if !available(store, &layer.tenant, &part.digest).await? {
		return Ok(false);
	}
	checked.insert(part.digest.clone());
	Ok(true)
}

/// A missing indication schedules this work. It never authorizes a release.
/// The caller holds Task, space, placement, Layer and event locks for both
/// observations, so that a handover cannot reuse a previous decision.
///
/// The Runner keeps each Pod's archives apart, so a replaced Pod is one more
/// copy location (#1710). A Stint it saved is settled by the Tenant's copy;
/// any other Stint it recorded is looked up in its folder.
///
/// A copy made in this transaction can still roll back, so a pass that imports
/// a Runner archive commits only the copy. The next pass finds the copy in the
/// committed history, finishes the release and then releases the Runner's
/// archives (#1577).
pub(super) async fn reconcile(
	store: &Store,
	tx: &mut Transaction,
	layer: &mut TaskLayer,
	binding: &TaskPlacement,
	events: &mut [LayerCheckpoint],
) -> Result<()> {
	let runner = crate::bootstrap::operation_runner(store)?;
	let mut captures = history(tx, layer).await?;
	let committed: HashSet<(Uuid, String)> = captures
		.iter()
		.filter_map(|c| Some((c.stint_id, c.digest.clone()?)))
		.collect();
	let mut copies = HashSet::new();
	let mut recovered = Vec::new();
	// Stints whose Runner archive is already durable in Tenant storage.
	let mut held = Vec::new();
	let mut imported = false;
	let mut checked = HashSet::new();
	let mut stints: BTreeSet<_> = events.iter().map(|e| e.id).collect();
	stints.extend(captures.iter().map(|c| c.stint_id));
	stints.extend(layer.last_stint_id);
	// A Task that never started has no Stint, but still needs both PVC checks.
	if stints.is_empty() {
		stints.insert(layer.id);
	}
	for stint in stints {
		let inventory = inspect(&runner, binding, stint).await?;
		if inventory.claim != Claim::Missing {
			return returned(tx, layer, inventory.claim).await;
		}
		let event = events.iter().find(|e| e.id == stint);
		let Some(event) = event else {
			if inventory.data.is_some() || inventory.marker.is_some() {
				return Err(Error::Conflict(
					"Task Layer archive lacks a Stint record".into(),
				));
			}
			continue;
		};
		let data_durable = match &inventory.data {
			Some(part) => durable(store, layer, &committed, &mut checked, stint, part).await?,
			None => true,
		};
		let marker_durable = match &inventory.marker {
			Some(part) => durable(store, layer, &committed, &mut checked, stint, part).await?,
			None => true,
		};
		if inventory.data.is_some() || inventory.marker.is_some() {
			// A verified archive's digest is also written to its event before
			// the Runner copy goes, so a retry no longer needs the inventory.
			let unrecorded = inventory.verified && event.state != "saved" && event.digest.is_none();
			if data_durable && marker_durable && !unrecorded {
				held.push(stint);
			} else {
				imported = true;
			}
		}
		if let Some(digest) = &event.digest {
			remember(
				tx,
				&mut captures,
				record(event, "verified", Some(digest.clone()), None),
			)
			.await?;
		}
		// The inventory came from the current folder even when the
		// checkpoint still records the previous placement.
		let mut current = event.clone();
		current.pod_id = binding.fence.pod_id;
		current.pod_generation = binding.fence.pod_generation.get() as i64;
		let event = &current;
		if let Some(data) = inventory.data {
			let digest = if data_durable {
				data.digest
			} else {
				copy_part(store, tx, layer, binding, None, stint, data, false).await?
			};
			copies.insert(digest.clone());
			let (kind, versions) = if inventory.verified {
				recovered.push((stint, digest.clone()));
				("verified", inventory.versions)
			} else {
				("unverified_archive", None)
			};
			remember(
				tx,
				&mut captures,
				record(event, kind, Some(digest), versions),
			)
			.await?;
		}
		if let Some(marker) = inventory.marker {
			let digest = if marker_durable {
				marker.digest
			} else {
				copy_part(store, tx, layer, binding, None, stint, marker, true).await?
			};
			copies.insert(digest.clone());
			let kind = if inventory.verified {
				"marker"
			} else {
				"unverified_marker"
			};
			remember(tx, &mut captures, record(event, kind, Some(digest), None)).await?;
		}
	}
	// A replaced Pod's archives stay in its folder; only the current Pod's
	// are released after the Tenant copy commits (#1710).
	for (stint, prior) in prior_pods(binding, events, &captures) {
		if settled(store, layer, &mut checked, stint, events, &captures).await? {
			continue;
		}
		let Some(archive) = inspect_prior(&runner, binding, prior, stint).await? else {
			continue;
		};
		let Some(event) = events.iter().find(|e| e.id == stint) else {
			if archive.data.is_some() || archive.marker.is_some() {
				return Err(Error::Conflict(
					"Task Layer archive lacks a Stint record".into(),
				));
			}
			continue;
		};
		for (part, marker) in [(archive.data, false), (archive.marker, true)] {
			let Some(part) = part else {
				continue;
			};
			let digest = if durable(store, layer, &committed, &mut checked, stint, &part).await? {
				part.digest
			} else {
				imported = true;
				copy_part(store, tx, layer, binding, Some(prior), stint, part, marker).await?
			};
			copies.insert(digest.clone());
			let (kind, versions) = match (marker, archive.verified) {
				(false, true) => {
					recovered.push((stint, digest.clone()));
					("verified", archive.versions)
				}
				(false, false) => ("unverified_archive", None),
				(true, true) => ("marker", None),
				(true, false) => ("unverified_marker", None),
			};
			let mut capture = record(event, kind, Some(digest), versions);
			capture.pod_id = prior.pod_id;
			capture.pod_generation = prior.pod_generation;
			remember(tx, &mut captures, capture).await?;
		}
	}
	if imported {
		// Commit the copies first. The next pass releases the Runner's archives.
		for event in events.iter_mut() {
			if event.state == "saved" || event.digest.is_some() {
				continue;
			}
			if let Some((_, digest)) = recovered.iter().find(|(id, _)| *id == event.id) {
				// A checkpoint row holds a digest only as `uploaded` or
				// `saved`: the Tenant copy is committed and the Runner's copy
				// is released later, like a delivered checkpoint.
				event.state = "uploaded".into();
				event.digest = Some(digest.clone());
				LayerCheckpoint::objects()
					.save_with_executor(&mut **tx, event)
					.await
					.map_err(DbError::from)?;
			}
		}
		return Ok(());
	}
	// Check after importing every copy. An archive can also be present on
	// another Stint under the same content address.
	let mut losses = Vec::new();
	for capture in &captures {
		let Some(hash) = &capture.digest else {
			continue;
		};
		if checked.contains(hash) {
			continue;
		}
		if available(store, &layer.tenant, hash).await? {
			checked.insert(hash.clone());
		} else if copies.contains(hash) || capture.kind != "verified" {
			return Err(Error::Conflict(
				"Task Layer preservation unconfirmed".into(),
			));
		} else {
			let mut loss = capture.clone();
			loss.id = Uuid::new_v4();
			loss.kind = "subsequent_loss".into();
			loss.captured_at = Utc::now();
			losses.push(loss);
		}
	}
	verify_versions(store, tx, layer, &captures).await?;
	if !runner
		.confirm_missing_layer(binding)
		.await
		.map_err(Error::from)?
	{
		return returned(tx, layer, Claim::Unidentified).await;
	}
	for loss in losses {
		if layer.stint_delta == loss.digest {
			layer.stint_delta = None;
		}
		remember(tx, &mut captures, loss).await?;
	}
	for event in events {
		if event.state == "saved" {
			continue;
		}
		if let Some((_, digest)) = recovered.iter().find(|(id, _)| *id == event.id)
			&& event.digest.is_none()
		{
			event.digest = Some(digest.clone());
		}
		if event.digest.is_some() {
			// Preserve an uploaded checkpoint's history even when its bytes
			// subsequently disappeared. The separate loss record remains.
			event.state = "saved".into();
		} else {
			event.state = "missing".into();
			remember(tx, &mut captures, record(event, "uncaptured", None, None)).await?;
		}
		LayerCheckpoint::objects()
			.save_with_executor(&mut **tx, event)
			.await
			.map_err(DbError::from)?;
	}
	TaskPod::objects()
		.delete_with_executor(&mut **tx, binding.fence.pod_id)
		.await
		.map_err(DbError::from)?;
	layer.volume_status = Some("missing".into());
	layer.released_at = Some(Utc::now());
	layer.prune_retry_at = None;
	layer.retake_at = None;
	layer.unsaved_at = None;
	layer.preservation_blocked = None;
	TaskLayer::objects()
		.save_with_executor(&mut **tx, layer)
		.await
		.map_err(DbError::from)?;
	// Release the Runner copies last. A failure rolls the release back and
	// the cleanup retry repeats it; the Tenant copies were committed earlier.
	for stint in held {
		runner
			.release_checkpoint(binding, stint)
			.await
			.map_err(Error::from)?;
	}
	Ok(())
}

/// The Stints a replaced Pod recorded, with that Pod and the generation it
/// recorded them at (#1710).
fn prior_pods(
	binding: &TaskPlacement,
	events: &[LayerCheckpoint],
	captures: &[LayerCapture],
) -> Vec<(Uuid, PriorPod)> {
	// A folder is keyed by Pod and Stint. Older requeues stamped the current
	// generation on an earlier Pod id. Prefer its original recorded capture.
	let mut locations = std::collections::BTreeMap::new();
	for c in captures {
		locations
			.entry((c.stint_id, c.pod_id))
			.and_modify(|g: &mut i64| *g = (*g).min(c.pod_generation))
			.or_insert(c.pod_generation);
	}
	for event in events {
		locations
			.entry((event.id, event.pod_id))
			.or_insert(event.pod_generation);
	}
	let current = binding.fence.pod_id;
	locations
		.into_iter()
		.filter_map(move |((stint, pod_id), pod_generation)| {
			(pod_id != current).then_some((
				stint,
				PriorPod {
					pod_id,
					pod_generation,
				},
			))
		})
		.collect()
}

/// A Stint whose saved checkpoint is in the Tenant's storage needs no other
/// copy location (#1710 decision 1). A Stint without a checkpoint record is
/// settled by a verified capture there.
async fn settled(
	store: &Store,
	layer: &TaskLayer,
	checked: &mut HashSet<String>,
	stint: Uuid,
	events: &[LayerCheckpoint],
	captures: &[LayerCapture],
) -> Result<bool> {
	let digest = match events.iter().find(|e| e.id == stint) {
		Some(event) if event.state == "saved" => event.digest.as_deref(),
		Some(_) => None,
		None => captures
			.iter()
			.find(|c| c.stint_id == stint && c.kind == "verified" && c.digest.is_some())
			.and_then(|c| c.digest.as_deref()),
	};
	let Some(hash) = digest else {
		return Ok(false);
	};
	if checked.contains(hash) {
		return Ok(true);
	}
	if !available(store, &layer.tenant, hash).await? {
		return Ok(false);
	}
	checked.insert(hash.to_owned());
	Ok(true)
}

async fn returned(tx: &mut Transaction, layer: &mut TaskLayer, claim: Claim) -> Result<()> {
	layer.preservation_blocked = None;
	if claim == Claim::Original {
		layer.volume_status = None;
		layer.prune_retry_at = None;
	} else {
		layer.volume_status = Some("unidentified".into());
		layer.prune_retry_at = Some(Utc::now() + chrono::Duration::seconds(15));
	}
	TaskLayer::objects()
		.save_with_executor(&mut **tx, layer)
		.await
		.map_err(DbError::from)?;
	Ok(())
}

/// Pin the exact lowers before the Runner starts writing. A failed upload or a
/// process restart must not let a later rebase collect the previous inputs.
/// Only the versions returned with a verified archive establish its provenance.
pub(super) async fn pin_inputs(
	store: &Store,
	layer: &TaskLayer,
	binding: &TaskPlacement,
	event: &LayerCheckpoint,
) -> Result<()> {
	let mut tx = store
		.control_pool
		.begin(&aidash_application::tenancy::TenancyScope::tenant(
			&layer.tenant,
		)?)
		.await?;
	lock_generation(&mut *tx, &layer.tenant, binding.fence).await?;
	let mut rows = history(&mut tx, layer).await?;
	let versions = Versions {
		base: layer.base_version_id,
		inherited: layer.inherited_version_id,
	};
	remember(
		&mut tx,
		&mut rows,
		record(event, "inputs", None, Some(versions)),
	)
	.await?;
	tx.commit().await?;
	Ok(())
}
