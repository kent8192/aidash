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
	bases::store_content(store, tx, &layer.tenant, digest, part.bytes, Box::pin(file)).await?;
	Ok(part.digest)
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
		.layer_id(event.layer_id)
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

pub(super) async fn remember(
	tx: &mut Transaction,
	history: &mut Vec<LayerCapture>,
	capture: LayerCapture,
) -> Result<()> {
	if history.iter().any(|c| {
		c.stint_id == capture.stint_id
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

/// A missing indication schedules this work. It never authorizes a release.
/// The caller holds Task, space, placement, Layer and event locks for both
/// observations, so that a handover cannot reuse a previous decision.
///
/// The Runner keeps each Pod's archives apart, so a replaced Pod is one more
/// copy location (#1710). A Stint it saved is settled by the Tenant's copy;
/// any other Stint it recorded is looked up in its folder.
pub(super) async fn reconcile(
	store: &Store,
	tx: &mut Transaction,
	layer: &mut TaskLayer,
	binding: &TaskPlacement,
	events: &mut [LayerCheckpoint],
) -> Result<()> {
	let runner = crate::bootstrap::operation_runner(store)?;
	let mut captures = history(tx, layer).await?;
	let mut held = Held::default();
	let mut stints: BTreeSet<_> = events.iter().map(|e| e.id).collect();
	stints.extend(captures.iter().map(|c| c.stint_id));
	stints.extend(layer.last_stint_id);
	// A Task that never started has no Stint, but still needs both PVC checks.
	if stints.is_empty() {
		stints.insert(layer.id);
	}
	for &stint in &stints {
		let inventory = inspect(&runner, binding, stint).await?;
		if inventory.claim != Claim::Missing {
			return returned(tx, layer, inventory.claim).await;
		}
		let event = events.iter().find(|e| e.id == stint);
		let archive = Archive {
			data: inventory.data,
			marker: inventory.marker,
			verified: inventory.verified,
			versions: inventory.versions,
		};
		let Some(event) = event else {
			if archive.data.is_some() || archive.marker.is_some() {
				return Err(Error::Conflict(
					"Task Layer archive lacks a Stint record".into(),
				));
			}
			continue;
		};
		if let Some(digest) = &event.digest {
			remember(
				tx,
				&mut captures,
				record(event, "verified", Some(digest.clone()), None),
			)
			.await?;
		}
		absorb(
			store,
			tx,
			layer,
			binding,
			None,
			event,
			archive,
			&mut captures,
			&mut held,
		)
		.await?;
	}
	let mut stored = Stored::default();
	for (stint, prior) in prior_pods(binding, events, &captures) {
		if settled(store, &layer.tenant, &mut stored, stint, events, &captures).await? {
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
		absorb(
			store,
			tx,
			layer,
			binding,
			Some(prior),
			event,
			archive,
			&mut captures,
			&mut held,
		)
		.await?;
	}
	// Check after importing every copy. An archive can also be present on
	// another Stint under the same content address.
	let mut losses = Vec::new();
	for capture in &captures {
		let Some(hash) = &capture.digest else {
			continue;
		};
		if stored.has(store, &layer.tenant, hash).await? {
			continue;
		}
		if held.copies.contains(hash) || capture.kind != "verified" {
			return Err(Error::Conflict(
				"Task Layer preservation unconfirmed".into(),
			));
		}
		let mut loss = capture.clone();
		loss.id = Uuid::new_v4();
		loss.kind = "subsequent_loss".into();
		loss.captured_at = Utc::now();
		losses.push(loss);
	}
	let recovered = held.recovered;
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
	Ok(())
}

/// What preservation has copied into the Tenant's storage so far.
#[derive(Default)]
struct Held {
	copies: HashSet<String>,
	recovered: Vec<(Uuid, String)>,
}

/// Each digest's presence in the Tenant's storage, read once.
#[derive(Default)]
struct Stored(std::collections::HashMap<String, bool>);

impl Stored {
	async fn has(&mut self, store: &Store, tenant: &str, hash: &str) -> Result<bool> {
		if let Some(&known) = self.0.get(hash) {
			return Ok(known);
		}
		let present = available(store, tenant, hash).await?;
		self.0.insert(hash.to_owned(), present);
		Ok(present)
	}
}

/// The Stints a replaced Pod recorded, with that Pod and the generation it
/// recorded them at (#1710).
fn prior_pods(
	binding: &TaskPlacement,
	events: &[LayerCheckpoint],
	captures: &[LayerCapture],
) -> std::collections::BTreeMap<Uuid, PriorPod> {
	let mut prior = std::collections::BTreeMap::new();
	for (stint, pod_id, pod_generation) in events
		.iter()
		.map(|e| (e.id, e.pod_id, e.pod_generation))
		.chain(
			captures
				.iter()
				.map(|c| (c.stint_id, c.pod_id, c.pod_generation)),
		) {
		if pod_id != binding.fence.pod_id {
			prior.entry(stint).or_insert(PriorPod {
				pod_id,
				pod_generation,
			});
		}
	}
	prior
}

/// A Stint whose saved checkpoint is in the Tenant's storage needs no other
/// copy location (#1710 decision 1). A Stint without a checkpoint record is
/// settled by a verified capture there.
async fn settled(
	store: &Store,
	tenant: &str,
	stored: &mut Stored,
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
	match digest {
		Some(hash) => stored.has(store, tenant, hash).await,
		None => Ok(false),
	}
}

/// Copy one Stint's Runner archive and its marker into the Tenant's storage.
#[allow(clippy::too_many_arguments)]
async fn absorb(
	store: &Store,
	tx: &mut Transaction,
	layer: &TaskLayer,
	binding: &TaskPlacement,
	prior: Option<PriorPod>,
	event: &LayerCheckpoint,
	archive: Archive,
	captures: &mut Vec<LayerCapture>,
	held: &mut Held,
) -> Result<()> {
	let stint = event.id;
	if let Some(data) = archive.data {
		let digest = copy_part(store, tx, layer, binding, prior, stint, data, false).await?;
		held.copies.insert(digest.clone());
		let (kind, versions) = if archive.verified {
			held.recovered.push((stint, digest.clone()));
			("verified", archive.versions)
		} else {
			("unverified_archive", None)
		};
		remember(tx, captures, record(event, kind, Some(digest), versions)).await?;
	}
	if let Some(marker) = archive.marker {
		let digest = copy_part(store, tx, layer, binding, prior, stint, marker, true).await?;
		held.copies.insert(digest.clone());
		let kind = if archive.verified {
			"marker"
		} else {
			"unverified_marker"
		};
		remember(tx, captures, record(event, kind, Some(digest), None)).await?;
	}
	Ok(())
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
